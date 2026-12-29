#![cfg(test)]

mod live;
mod manager;
mod policy;

use std::collections::BTreeMap;
use std::future::{Future, pending};
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::{Router, routing::post};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_router::router_runtime_settings::RouterRuntimeSettings;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::{
    state::ProxyConfigState, supported_db_objects::should_load_db_object,
};
use betterlite_server_ops::cache_settings_read::route::stored_cipher;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use betterlite_server_ops::coordination_redis_routes::read::settings_response;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use betterlite_server_ops::plugin_routes::claim::{SALT_VARIABLE, verify_plugin_session_claim};
use betterlite_server_ops::settings_api::SettingsState;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{Instant, timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{callbacks, mount_config, settings};
use crate::admin_settings_views::{ALERTING_SETTINGS_PATH, MODEL_SETTINGS_PATH};
use crate::alerting::runtime::update::RuntimeUpdate;
use crate::app::callbacks::audit_startup::tests::support::RecordingLogger;
use crate::app::spend::cli_writer_store;
use crate::auth::route_match::admit;
use crate::proxy_router::tests::router_from_config;
use crate::routes;
use crate::routes::tests::{empty_config, state_for, state_from, state_in, state_over};
use crate::server::inputs::StartupOutputs;
use crate::state::ServerState;
use crate::state::audit_sink::Slot;
use crate::state::audit_sink::tests::{outputs_with, started_service};
use crate::state::auth_key_lookup::tests::database;
use betterlite_cache::dual_cache::CacheOptions;
use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::{audit_events::enums::AuditAction, auth_context::master_key_context};
use betterlite_server_management::allowed_ip_routes::audit::{
    AllowedIpAudit, submit_allowed_ip_audit,
};
use betterlite_server_management::{
    config_override_support::environment::EnvironmentSnapshot, env_value_codec::decrypt_env,
    ui_theme_routes::ports::ReloadedConfig,
};
use betterlite_server_ops::coordination_redis_routes::audit::{
    AuditAdmission, CoordinationRedisAuditEntry,
};
use secrecy::SecretString;

const MASTER_KEY: &str = "sk-config-master";
const MASTER: &str = "general_settings:\n  master_key: sk-config-master\n";
const PLUGIN_UPDATE: &str = r#"{"field_name": "plugins", "field_value": [{"name": "docs", "url": "http://plugin.test"}], "config_type": "general_settings"}"#;

#[derive(Deserialize)]
struct ProviderName {
    name: String,
}

#[derive(Deserialize)]
struct ErrorDetail {
    detail: ErrorText,
}

#[derive(Deserialize)]
struct ErrorText {
    error: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ListedPlugin {
    name: String,
    display_name: String,
    url: String,
}

fn config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

async fn send(
    app: &Router,
    method: Method,
    path: &str,
    key: Option<&str>,
    payload: &'static str,
) -> (StatusCode, Vec<u8>) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(secret) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {secret}"));
    }
    if !payload.is_empty() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(payload)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, body.to_vec())
}

fn booted() -> Router {
    routes::tests::router(state_for(&config(MASTER)), Router::new(), Router::new())
}

#[rstest]
#[case::cache_requests(Method::GET, "/cost_optimization/prompt_caching/requests")]
#[case::cache_prediction(Method::POST, "/cost/predict-cache")]
#[case::banner(Method::GET, "/get/user_banner")]
#[case::model_settings(Method::GET, MODEL_SETTINGS_PATH)]
#[case::alerting_settings(Method::GET, ALERTING_SETTINGS_PATH)]
#[case::config_update(Method::POST, "/config/update")]
#[case::field_update(Method::POST, "/config/field/update")]
#[case::field_info(Method::GET, "/config/field/info?field_name=max_parallel_requests")]
#[case::config_list(Method::GET, "/config/list?config_type=general_settings")]
#[case::field_delete(Method::POST, "/config/field/delete")]
#[case::delete_callback(Method::POST, "/config/callback/delete")]
#[case::get_callbacks(Method::GET, "/get/config/callbacks")]
#[case::yaml(Method::GET, "/config/yaml")]
#[case::plugin_list(Method::GET, "/api/plugins")]
#[case::plugin_token(Method::GET, "/api/plugins/auth-token")]
#[case::plugin_proxy(Method::POST, "/plugin-proxy/docs/health")]
#[case::proxy_get(Method::GET, "/plugin-proxy/docs/health")]
#[case::proxy_put(Method::PUT, "/plugin-proxy/docs/health")]
#[case::proxy_delete(Method::DELETE, "/plugin-proxy/docs/health")]
#[case::proxy_patch(Method::PATCH, "/plugin-proxy/docs/health")]
#[case::proxy_options(Method::OPTIONS, "/plugin-proxy/docs/health")]
#[case::proxy_head(Method::HEAD, "/plugin-proxy/docs/health")]
#[case::plugin_proxy_root(Method::HEAD, "/plugin-proxy/docs/")]
#[tokio::test]
async fn oneshot_every_path_is_mounted_and_admitted(#[case] method: Method, #[case] path: &str) {
    let state = state_for(&empty_config());
    let app = mount_config(Router::new(), &state);
    let route = path.split('?').next().unwrap();
    assert!(admit(route, method.as_str()).is_ok(), "{path}");
    let (status, _body) = send(&app, method, path, None, "").await;
    assert_ne!(status, StatusCode::NOT_FOUND, "{path}");
    assert_ne!(status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
}

#[rstest]
#[case::model_settings(Method::GET, MODEL_SETTINGS_PATH)]
#[case::alerting_settings(Method::GET, ALERTING_SETTINGS_PATH)]
#[case::config_update(Method::POST, "/config/update")]
#[case::field_info(Method::GET, "/config/field/info?field_name=max_parallel_requests")]
#[case::plugin_list(Method::GET, "/api/plugins")]
#[case::plugin_token(Method::GET, "/api/plugins/auth-token")]
#[case::plugin_proxy(Method::POST, "/plugin-proxy/docs/health")]
#[case::callbacks(Method::GET, "/get/config/callbacks")]
#[case::delete_callback(Method::POST, "/config/callback/delete")]
#[tokio::test]
async fn oneshot_the_booted_proxy_asks_for_a_key(#[case] method: Method, #[case] path: &str) {
    let (status, _body) = send(&booted(), method, path, None, "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
}

#[rstest]
#[case::public(None)]
#[case::admin(Some(MASTER_KEY))]
#[tokio::test]
async fn oneshot_yaml_requires_a_body_even_for_public_access(#[case] key: Option<&str>) {
    let app = booted();
    let path = "/config/yaml";
    let (missing, _) = send(&app, Method::GET, path, key, "").await;
    assert_eq!(missing, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body) = send(&app, Method::GET, path, key, "{}").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_slice(), br#"{"hello":"world"}"#);
}

#[tokio::test]
async fn oneshot_callback_delete_requires_a_database() {
    let (status, body) = send(
        &booted(),
        Method::POST,
        "/config/callback/delete",
        Some(MASTER_KEY),
        r#"{"callback_name":"langfuse"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let reply: ErrorDetail = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        reply.detail.error,
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[derive(Deserialize)]
struct CallbackReply {
    router_settings: BTreeMap<String, JsonValue>,
    callbacks: Vec<CallbackView>,
    alerts: Vec<AlertView>,
}

#[derive(Deserialize)]
struct AlertView {
    name: String,
    active_alerts: Option<Vec<String>>,
    alerts_to_webhook: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
struct CallbackView {
    name: String,
    read_only: Option<bool>,
}

async fn callback_reply(app: &Router) -> CallbackReply {
    let (status, body) = send(
        app,
        Method::GET,
        "/get/config/callbacks",
        Some(MASTER_KEY),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn oneshot_callbacks_read_live_router_settings() {
    let loaded = config(&format!(
        "{MASTER}router_settings:\n  num_retries: 4\n  enable_weighted_failover: true\n  tag_routing_prefix: group-\n"
    ));
    let state = state_for(&loaded);
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    assert!(callback_reply(&app).await.router_settings.is_empty());
    assert!(
        state
            .shared
            .router
            .install(router_from_config(&loaded, false))
    );
    let reply = callback_reply(&app).await;
    assert_callback_defaults(&reply);
    let router = state.shared.router.get().unwrap();
    let values = BTreeMap::from([
        ("num_retries".to_owned(), JsonValue::from(0_i64)),
        ("allowed_fails".to_owned(), JsonValue::from(1_u32)),
        ("timeout".to_owned(), JsonValue::from(1.5_f64)),
        ("cooldown_time".to_owned(), JsonValue::from(2.5_f64)),
        ("retry_after".to_owned(), JsonValue::from(3.5_f64)),
    ]);
    *router.applied.write().unwrap() = Arc::new(AppliedSettings::from_values(&values).unwrap());
    let updated = callback_reply(&app).await;
    assert!(
        values
            .iter()
            .all(|(key, value)| updated.router_settings.get(key) == Some(value))
    );
    assert_eq!(
        updated.router_settings.get("tag_routing_prefix"),
        reply.router_settings.get("tag_routing_prefix")
    );
}

fn assert_callback_defaults(reply: &CallbackReply) {
    assert_eq!(
        reply.router_settings.get("num_retries"),
        Some(&JsonValue::from(4_i64))
    );
    assert_eq!(
        reply.router_settings.get("enable_weighted_failover"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        reply.router_settings.get("tag_routing_prefix"),
        Some(&JsonValue::from("group-"))
    );
    assert_eq!(
        reply.router_settings.get("model_group_retry_policy"),
        Some(&serde_json::from_str::<JsonValue>("{}").unwrap())
    );
}

#[tokio::test]
async fn oneshot_the_booted_proxy_lists_the_provider_settings() {
    let (status, body) = send(
        &booted(),
        Method::GET,
        MODEL_SETTINGS_PATH,
        Some(MASTER_KEY),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let providers: Vec<ProviderName> = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        providers.first().map(|provider| provider.name.as_str()),
        Some("openai")
    );
}

#[rstest]
#[case::alerting_settings(Method::GET, ALERTING_SETTINGS_PATH)]
#[case::field_info(Method::GET, "/config/field/info?field_name=max_parallel_requests")]
#[case::config_list(Method::GET, "/config/list?config_type=general_settings")]
#[tokio::test]
async fn oneshot_without_a_database_the_admin_reads_db_not_connected(
    #[case] method: Method,
    #[case] path: &str,
) {
    let (status, body) = send(&booted(), method, path, Some(MASTER_KEY), "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    let reply: ErrorDetail = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        reply.detail.error,
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

// the field update re-registers the PluginRegistry in Shared, so the next /api/plugins call lists what it saved
#[tokio::test]
async fn oneshot_a_plugin_saved_through_the_field_update_is_listed() {
    let fixture = database().await;
    let loaded = config(&format!(
        "{MASTER}  database_url: {}\n",
        fixture.options.url.expose_secret()
    ));
    let store = cli_writer_store(&state_for(&loaded)).expect("the writer store builds");
    let state = state_over(&loaded, Some(RoutedStores::writer_only(Arc::clone(&store))));
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let path = "/config/field/update";
    let (saved, _row) = send(&app, Method::POST, path, Some(MASTER_KEY), PLUGIN_UPDATE).await;
    assert_eq!(saved, StatusCode::OK);
    let (status, body) = send(&app, Method::GET, "/api/plugins", Some(MASTER_KEY), "").await;
    assert_eq!(status, StatusCode::OK);
    let listed: Vec<ListedPlugin> = serde_json::from_slice(&body).unwrap();
    let expected = ListedPlugin {
        name: "docs".to_owned(),
        display_name: "docs".to_owned(),
        url: "http://plugin.test".to_owned(),
    };
    assert_eq!(listed, [expected]);
    drop(app);
    drop(state);
    drop(store);
    fixture.close_async().await.unwrap();
}

fn register_logger(registry: &RwLock<CallbackRegistry>, name: &str) {
    let identity = CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    };
    let logger = RecordingLogger {
        name: name.to_owned(),
        delivered: Mutex::new(Vec::new()),
    };
    let sink = CallbackSink::Logger(Arc::new(logger));
    let registration = registry
        .write()
        .unwrap()
        .register(identity, sink, CallbackList::Success);
    assert_eq!(registration, Registration::Registered);
}

struct SavedCallbacks;

#[async_trait]
impl ConfigOverlayPort for SavedCallbacks {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        let values: BTreeMap<String, JsonValue> = serde_json::from_str(
            r#"{"litellm_settings":{"success_callback":["langfuse","otel"],"mcp_tool_search":{"enabled":true}},"general_settings":{"alerting":["slack"]}}"#,
        ).unwrap();
        Ok(ConfigWithBaseline::with_baseline(values.clone(), values))
    }

    async fn serve_pass_through_endpoints(
        &self,
        _db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        Err(ConfigOverlayPortError::PassThrough)
    }
}

struct DeploymentRefresh {
    calls: AtomicUsize,
    live: Arc<AsyncMutex<ProxyConfigState>>,
    overlay: Arc<dyn ConfigOverlayPort>,
    applied: Mutex<RouterRuntimeSettings>,
}

impl DeploymentSyncPort for DeploymentRefresh {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !should_load_db_object(&self.live.lock().await.general_settings, "models") {
                return;
            }
            let config = self.overlay.reload_config().await.unwrap();
            if let Some(row) = config.values.get("router_settings") {
                let mut values: BTreeMap<String, JsonValue> =
                    serde_json::from_value(row.clone()).unwrap();
                *self.applied.lock().unwrap() = RouterRuntimeSettings {
                    routing_groups_input: values.remove("routing_groups"),
                    values,
                };
            }
        })
    }

    fn router_settings(&self) -> Option<RouterRuntimeSettings> {
        Some(self.applied.lock().unwrap().clone())
    }
}

#[tokio::test]
async fn oneshot_callbacks_read_slack_changes_on_the_next_request() {
    let started = started_service(true);
    let mut startup = outputs_with(&started.service);
    startup.config_sync.config_overlay = Arc::new(SavedCallbacks);
    let state = state_from(&config(MASTER), startup).await;
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let update: RuntimeUpdate = serde_json::from_str(
        r#"{"alert_types":["budget_alerts"],"alert_to_webhook_url":{"budget_alerts":"https://example.test/alerts"}}"#,
    ).unwrap();
    state
        .shared
        .proxy_logging
        .slack_alerting()
        .update_values(update)
        .unwrap();
    let reply = callback_reply(&app).await;
    let slack = reply.alerts.iter().find(|row| row.name == "slack").unwrap();
    assert_eq!(slack.active_alerts.as_ref().unwrap(), &["budget_alerts"]);
    let webhooks = slack.alerts_to_webhook.as_ref().unwrap();
    assert_eq!(
        webhooks.get("budget_alerts").unwrap(),
        "https://example.test/alerts"
    );
    started.service.shutdown().await;
}

#[tokio::test]
async fn oneshot_delete_persists_audits_and_refreshes_deployments() {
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
    let (status, _) = send(
        &app,
        Method::POST,
        "/config/callback/delete",
        Some(MASTER_KEY),
        r#"{"callback_name":"langfuse"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let fields = &state.shared.general_settings.state;
    let storage = fields.database.as_ref().unwrap();
    let saved = storage
        .rows
        .config_param("litellm_settings")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.get("success_callback"),
        Some(&JsonValue::Array(vec![JsonValue::from("otel")]))
    );
    assert_eq!(refresh.calls.load(Ordering::SeqCst), 1);
    started.service.shutdown().await;
    let delivered = started.logger.delivered.lock().unwrap().clone();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered.first().unwrap().object_id, "litellm_settings");
    drop(app);
    drop(state);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn oneshot_callbacks_show_integrations_and_hide_native_loggers() {
    let state = state_for(&config(MASTER));
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    register_logger(&state.shared.callbacks, "langfuse");
    register_logger(&state.shared.callbacks, "ProxyInternal");
    let registry = callbacks::settings(&state).callbacks;
    assert_eq!(
        registry.class_str_for_name("langfuse").as_deref(),
        Some("langfuse")
    );
    assert_eq!(registry.class_str_for_name("ProxyInternal"), None);
    let reply = callback_reply(&app).await;
    assert!(
        !reply
            .callbacks
            .iter()
            .any(|entry| entry.name == "ProxyInternal")
    );
    assert!(
        reply
            .callbacks
            .iter()
            .any(|row| row.name == "langfuse" && row.read_only == Some(true))
    );
}

#[tokio::test]
async fn oneshot_latency_arguments_include_the_router_defaults() {
    let loaded = config(&format!(
        "{MASTER}router_settings:\n  routing_strategy: latency-based-routing\n  routing_strategy_args: {{max_latency_list_size: 3}}\n"
    ));
    let state = state_for(&loaded);
    assert!(
        state
            .shared
            .router
            .install(router_from_config(&loaded, false))
    );
    let app = routes::tests::router(state, Router::new(), Router::new());
    let reply = callback_reply(&app).await;
    let args = reply.router_settings["routing_strategy_args"]
        .as_str()
        .unwrap();
    let values: BTreeMap<String, JsonValue> = serde_json::from_str(args).unwrap();
    assert_eq!(values.len(), 4);
    assert_eq!(
        values.get("max_latency_list_size"),
        Some(&JsonValue::from(3_i64))
    );
    assert_eq!(values.get("ttl"), Some(&JsonValue::from(3_600.0_f64)));
    assert_eq!(values.get("ttft_percentile"), Some(&JsonValue::Null));
}

async fn with_overlay(
    loaded: &Config,
    mut startup: StartupOutputs,
    overlay: Arc<dyn ConfigOverlayPort>,
) -> (Arc<ServerState>, Arc<DeploymentRefresh>) {
    let store = cli_writer_store(&state_for(loaded)).unwrap();
    let sync = &mut startup.config_sync;
    let refresh = Arc::new(DeploymentRefresh {
        calls: AtomicUsize::new(0),
        live: Arc::clone(&sync.live_config),
        overlay: Arc::clone(&overlay),
        applied: Mutex::default(),
    });
    startup.db = Some(Arc::clone(&store));
    startup.routed_db = Some(RoutedStores::writer_only(store));
    startup.model_sync.deployment_sync = Arc::<DeploymentRefresh>::clone(&refresh);
    sync.config_overlay = overlay;
    sync.cipher = stored_cipher(loaded.general_settings.cipher.clone());
    sync.live_config.lock().await.store_model_in_db = true;
    Arc::get_mut(&mut startup.proxy_config)
        .unwrap()
        .store_model_in_db = true;
    (state_from(loaded, startup).await, refresh)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginSession {
    session_claim: String,
}

#[tokio::test]
async fn oneshot_plugin_token_uses_the_live_registry_and_default_audience() {
    temp_env::async_with_vars([(SALT_VARIABLE, Some("test-salt"))], async {
        let state = state_for(&config(MASTER));
        let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
        let path = "/api/plugins/auth-token";
        let (unknown, _) = send(&app, Method::GET, path, Some(MASTER_KEY), "").await;
        assert_eq!(unknown, StatusCode::NOT_FOUND);
        let settings = serde_json::from_str(
            r#"{"plugins":[{"name":"litellm-platform-plugin","url":"http://plugin.test","plugin_key":"sk-ignored","display_name":"Platform"}]}"#,
        ).unwrap();
        state.shared.plugins.replace_from_settings(&settings).unwrap();
        let (status, body) = send(&app, Method::GET, path, Some(MASTER_KEY), "").await;
        assert_eq!(status, StatusCode::OK);
        let reply: PluginSession = serde_json::from_slice(&body).unwrap();
        let claim = verify_plugin_session_claim("litellm-platform-plugin", &reply.session_claim).unwrap();
        assert_eq!(claim.plugin, "litellm-platform-plugin");
        assert_eq!(claim.user_role, "proxy_admin");
        let (listed, bytes) = send(&app, Method::GET, "/api/plugins", Some(MASTER_KEY), "").await;
        assert_eq!(listed, StatusCode::OK);
        let plugins: Vec<ListedPlugin> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(plugins.first().unwrap().display_name, "Platform");
    }).await;
}

#[rstest]
#[case::theme("/get/ui_theme_settings", StatusCode::OK)]
#[case::flags("/get/ui_settings", StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn oneshot_settings_share_one_pair_and_keep_the_public_boundary(
    #[case] public: &str,
    #[case] expected: StatusCode,
) {
    let state = state_for(&config(MASTER));
    let pair = settings::routes(&state);
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    assert!(Arc::ptr_eq(&pair, &settings::routes(&state)));
    let keyed = "/get/internal_user_settings";
    let (missing, _) = send(&app, Method::GET, keyed, None, "").await;
    assert_eq!(missing, StatusCode::UNAUTHORIZED);
    let (admin, _) = send(&app, Method::GET, keyed, Some(MASTER_KEY), "").await;
    assert_ne!(admin, StatusCode::NOT_FOUND);
    assert_ne!(admin, StatusCode::UNAUTHORIZED);
    let (status, body) = send(&app, Method::GET, public, None, "").await;
    assert_eq!(status, expected);
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        let reply: ErrorDetail = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            reply.detail.error,
            "Database not connected. Please connect a database."
        );
    }
    let (wrong_side, _) = send(&pair.keyed, Method::GET, public, None, "").await;
    assert_eq!(wrong_side, StatusCode::NOT_FOUND);
    let (exposed, _) = send(&pair.public, Method::GET, keyed, None, "").await;
    assert_eq!(exposed, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn oneshot_audit_ports_read_shared_audit() {
    let fixture = database().await;
    let url = fixture.options.url.expose_secret();
    let loaded = config(&format!("{MASTER}  database_url: {url}\n"));
    let started = started_service(true);
    let startup = outputs_with(&started.service);
    let slot = Arc::clone(&startup.audit);
    let (state, _) = with_overlay(&loaded, startup, Arc::new(SavedCallbacks)).await;
    assert!(Arc::ptr_eq(&state.shared.audit.service, &slot));
    let tracker = TaskTracker::new();
    let parts = Slot::parts_with_tracker(&state, &tracker);
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    patch(&app, "/update/internal_user_settings", r#"{"teams":[]}"#).await;
    patch(
        &app,
        "/update/ui_settings",
        r#"{"disable_agents_for_internal_users":true}"#,
    )
    .await;
    assert_eq!(tracker.len(), 1);
    tracker.close();
    tracker.wait().await;
    let ui = settings::build(&state).ui.store.unwrap();
    let saved = ui.stored_ui_settings().await.unwrap().unwrap();
    assert!(saved.contains("disable_agents_for_internal_users"));
    drop(ui);
    started.service.shutdown().await;
    let delivered = started.logger.delivered.lock().unwrap().clone();
    assert!(
        delivered
            .iter()
            .any(|row| row.object_id == "default_internal_user_params")
    );
    assert!(delivered.iter().any(|row| row.object_id == "ui_settings"));
    drop(parts);
    drop(app);
    drop(state);
    fixture.close_async().await.unwrap();
}

async fn patch(app: &Router, path: &str, body: &'static str) {
    let (status, reply) = send(app, Method::PATCH, path, Some(MASTER_KEY), body).await;
    assert_eq!(status, StatusCode::OK, "{path} {reply:?}");
}

#[tokio::test]
async fn oneshot_settings_use_the_shared_queue() {
    let started = started_service(true);
    let state = state_from(&config(MASTER), outputs_with(&started.service)).await;
    let ports = settings::build(&state);
    let ips = ports.allowed_ips.audit;
    assert_eq!(ips.new_record_id(), "audit-id-1");
    assert_eq!(ips.record_time(), started.service.clock.now());
    let entry = AllowedIpAudit {
        action: AuditAction::Updated,
        before: &[],
        after: &[JsonValue::from("127.0.0.1")],
        caller: &CallerIdentity::default(),
    };
    submit_allowed_ip_audit(ips.as_ref(), &entry);
    let redis = ports.coordination.audit;
    assert!(redis.enabled());
    let update = CoordinationRedisAuditEntry {
        action: AuditAction::Updated,
        litellm_changed_by: None,
        user_id: None,
        api_key: None,
        before_value: "{}".to_owned(),
        updated_values: "{}".to_owned(),
    };
    assert_eq!(redis.submit(update), AuditAdmission::Accepted);
    started.service.shutdown().await;
    let delivered = started.logger.delivered.lock().unwrap();
    assert!(
        delivered
            .iter()
            .any(|row| row.object_id == "coordination_redis")
    );
    assert!(
        delivered
            .iter()
            .any(|row| row.object_id == "general_settings")
    );
}

#[tokio::test]
async fn oneshot_settings_select_the_shared_secret_manager() {
    let loaded = config(&format!(
        "{MASTER}  key_management_settings:\n    primary_secret_name: primary\n"
    ));
    let env = EnvironmentSnapshot {
        values: BTreeMap::from([
            ("HCP_VAULT_TOKEN".to_owned(), "token".to_owned()),
            ("CYBERARK_API_KEY".to_owned(), "secret".to_owned()),
        ]),
    };
    let state = state_in(&loaded, env.values.clone());
    let ports = settings::build(&state);
    let mut runtime = ports.vault.runtime.lock().unwrap();
    let mut other = ports.cyberark.runtime.lock().unwrap();
    assert_eq!(runtime.environment.boot, env.values);
    assert!(runtime.environment.overlay.is_empty());
    let vault = &mut runtime.control;
    let cyber = &mut other.control;
    vault
        .initialize(KeyManagementSystem::HashicorpVault, &env)
        .unwrap();
    assert!(vault.vault_client().is_some());
    assert_eq!(
        cyber.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    let shared = &state.shared.secrets.manager;
    let active = shared.read().unwrap().clone().unwrap();
    let keys = active.settings.as_ref().unwrap();
    assert_eq!(keys.primary_secret_name.as_deref(), Some("primary"));
    assert!(keys.optional_params.is_empty());
    cyber
        .initialize(KeyManagementSystem::Cyberark, &env)
        .unwrap();
    assert!(cyber.cyberark_client().is_some());
    assert!(vault.vault_client().is_none());
    assert_eq!(vault.active_manager(), Some(KeyManagementSystem::Cyberark));
    cyber.drop_active_manager();
    assert!(shared.read().unwrap().is_none());
}

#[tokio::test]
async fn oneshot_coordination_projects_credentials_without_disclosing_them() {
    let env = BTreeMap::from([("REDIS_HOST".to_owned(), "cache".to_owned())]);
    let state = state_for(&empty_config());
    let ports = settings::build(&state);
    *state.shared.live_secrets.environment.lock().await = env;
    assert!(!ports.sso.store_model_in_db.enabled());
    assert!(!ports.theme.storage.store_model_in_db());
    assert!(!ports.coordination.audit.enabled());
    let redis = &ports.coordination.settings;
    let shared_config = state.shared.config_sync.live_config.as_ref();
    assert!(ptr::eq(redis.live().unwrap().config, shared_config));
    let saved = redis
        .decode(br#"{"settings":{"host":"os.environ/REDIS_HOST","password":"sensitive"}}"#)
        .unwrap();
    let params = redis.validated_params(&saved).await.unwrap();
    assert_eq!(params.host.as_deref(), Some("cache"));
    let settings = Some(&saved);
    let masked = redis.values(settings);
    let marker = JsonValue::from("***REDACTED***");
    assert_eq!(masked.get("password"), Some(&marker));
    assert_eq!(redis.mask(settings).get("host"), Some(&marker));
    assert_eq!(redis.merge_over_saved(&masked, settings), saved);
    assert!(redis.fields(settings).len() > 1);
    assert_eq!(
        redis.scrub("password sensitive", &saved),
        "password ***REDACTED***"
    );
    let reply = settings_response(&ports.coordination).await.unwrap();
    assert_eq!(reply.source, Some("environment"));
    assert_eq!(redis.current().await.unwrap(), None);
}

#[tokio::test]
async fn oneshot_settings_read_and_save_the_shared_overlay() {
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
    let ports = settings::build(&state);
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    patch(&app, "/update/mcp_tool_search_settings", r#"{"top_k":7}"#).await;
    drop(app);
    let overrides = &state.shared.config_sync.runtime_overrides;
    assert_eq!(
        overrides.get("mcp_tool_search").unwrap().get("top_k"),
        Some(&JsonValue::from(7_i64))
    );
    let overlay = &ports.allowed_ips.overlay;
    let mut values = overlay.reload_config().await.unwrap();
    assert!(values.contains_key("general_settings"));
    let general = serde_json::from_str(r#"{"coordination_redis":{"host":"cache"}}"#).unwrap();
    values.insert("general_settings".to_owned(), general);
    overlay.save_config(values).await.unwrap();
    let redis = &ports.coordination.settings;
    let current = redis.current().await.unwrap().unwrap();
    assert_eq!(current.get("host"), Some(&JsonValue::from("cache")));
    theme_changes(&state, &ports).await;
    sso_invalidation(&state, &ports).await;
    started.service.shutdown().await;
    drop(ports);
    drop(state);
    fixture.close_async().await.unwrap();
}

async fn sso_invalidation(state: &ServerState, ports: &SettingsState) {
    assert!(ports.sso.store_model_in_db.enabled());
    let cache = &state.shared.config_sync.config_cache;
    let key = "litellm_config:param:environment_variables";
    let options = CacheOptions {
        ttl: None,
        local_only: true,
        refresh_ttl: false,
    };
    cache.async_set_cache(key, &Json::Bool(true), options).await;
    assert_eq!(
        cache.async_get_cache(key, true).await,
        Some(Json::Bool(true))
    );
    let db = ports.sso.database.as_ref().unwrap();
    db.environment_variables
        .invalidate_environment()
        .await
        .unwrap();
    assert!(cache.async_get_cache(key, true).await.is_none());
}

async fn theme_changes(state: &ServerState, ports: &SettingsState) {
    let storage = &ports.theme.storage;
    assert!(storage.store_model_in_db());
    let section = serde_json::from_str(r#"{"ui_theme":"dark"}"#).unwrap();
    let config = ReloadedConfig {
        values: BTreeMap::from([("general_settings".to_owned(), section)]),
        baseline: None,
    };
    storage.save_config(config).await.unwrap();
    let fields = &state.shared.general_settings.state;
    let rows = &fields.database.as_ref().unwrap().rows;
    let general = rows
        .config_param("general_settings")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(general.get("ui_theme"), Some(&JsonValue::from("dark")));
    let changes = BTreeMap::from([("UI_LOGO_URL".to_owned(), Some("logo".to_owned()))]);
    storage.save_environment_variables(changes).await.unwrap();
    let variables = rows
        .config_param("environment_variables")
        .await
        .unwrap()
        .unwrap();
    let encrypted = variables.as_object().unwrap();
    let logo = JsonValue::from("logo");
    assert_ne!(encrypted.get("UI_LOGO_URL").unwrap(), &logo);
    let cipher = stored_cipher(state.config.general_settings.cipher.clone());
    let opened = decrypt_env(encrypted, &cipher);
    assert_eq!(opened.get("UI_LOGO_URL"), Some(&logo));
}

#[tokio::test]
async fn oneshot_team_budget_requires_the_team_handler_to_accept_the_update() {
    let state = state_for(&empty_config());
    let key = SecretString::from(MASTER_KEY);
    let caller = master_key_context(Some(&key), &key)
        .unwrap()
        .unwrap()
        .principal;
    let team = serde_json::from_str(r#"{"team_id":"docs","max_budget_in_team":1}"#).unwrap();
    let ports = settings::build(&state);
    assert!(ports.signup.budgets.update(&team, &caller).await.is_err());
    let handler = post(|| async { StatusCode::OK });
    let teams = Router::new().route("/team/update", handler);
    let app = mount_config(teams, &state);
    ports.signup.budgets.update(&team, &caller).await.unwrap();
    drop(app);
    assert!(ports.signup.budgets.update(&team, &caller).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oneshot_coordination_follows_the_response_cache() {
    let state = state_for(&config(MASTER));
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let source = || async {
        let path = "/coordination_redis/settings";
        let (status, body) = send(&app, Method::GET, path, Some(MASTER_KEY), "").await;
        assert_eq!(status, StatusCode::OK);
        let response: RedisSource = serde_json::from_slice(&body).unwrap();
        response.source
    };
    assert_eq!(source().await, None);
    let params = serde_json::from_str(r#"{"type":"redis","host":"127.0.0.1","port":1}"#).unwrap();
    let reinit = &state.shared.cache_reinit;
    assert!(reinit.init_cache_usage(&params).unwrap().is_some());
    assert_eq!(source().await.as_deref(), Some("cache_backend"));
    let local = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    assert!(reinit.init_cache_usage(&local).unwrap().is_none());
    assert_eq!(source().await, None);
}

#[derive(Deserialize)]
struct RedisSource {
    source: Option<String>,
}

struct StalledOverlay;

#[async_trait]
impl ConfigOverlayPort for StalledOverlay {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        pending().await
    }

    async fn serve_pass_through_endpoints(
        &self,
        _db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        Err(ConfigOverlayPortError::PassThrough)
    }
}

#[rstest]
#[case::keyed("/get/internal_user_settings", Some(MASTER_KEY))]
#[case::public("/get/ui_theme_settings", None)]
#[case::callbacks("/get/config/callbacks", Some(MASTER_KEY))]
#[tokio::test(start_paused = true)]
async fn oneshot_stalled_settings_time_out(#[case] path: &str, #[case] key: Option<&str>) {
    let started = started_service(true);
    let mut startup = outputs_with(&started.service);
    startup.config_sync.config_overlay = Arc::new(StalledOverlay);
    let state = state_from(&config(MASTER), startup).await;
    let app = routes::tests::router(state, Router::new(), Router::new());
    let start = Instant::now();
    let request = send(&app, Method::GET, path, key, "");
    let (status, body) = timeout(Duration::from_secs(31), request).await.unwrap();
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
    assert!(start.elapsed() >= Duration::from_secs(30));
    assert!(
        String::from_utf8(body)
            .unwrap()
            .contains("request timed out")
    );
    started.service.shutdown().await;
}
