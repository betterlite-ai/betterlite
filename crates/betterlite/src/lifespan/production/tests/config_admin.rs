use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header},
    routing,
};
use betterlite_config::sections::catalog_source::LOCAL_MODEL_COST_MAP_ENV;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::settings::settings_store::Resolution;
use betterlite_config::ui_settings::PTU_COST_ATTRIBUTION_SETTING;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server::proxy_logging::state::callbacks::callbacks;
use betterlite_server::server::inputs::offline::application_from_startup;
use betterlite_server_management::allowed_ip_routes::{
    ADD_ALLOWED_IP_PATH, DELETE_ALLOWED_IP_PATH, GET_ALLOWED_IPS_PATH,
};
use betterlite_server_management::ui_settings_routes::routes::GET_UI_SETTINGS_PATH;
use betterlite_server_mcp::proxy_config_state::{
    database::ConfigStateDatabase as _, state::ProxyConfigState,
};
use betterlite_server_ops::config_fields::rows::{OwnedConfigDatabase, RedisParamChangePublisher};
use betterlite_server_ops::search_settings_routes::decode::SearchKind;
use betterlite_server_ops::vault_config_routes;
use futures_util::future::{Either, select};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tempfile::TempDir;
use tokio::fs;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, MutexGuard};
use tokio::task::{JoinSet, yield_now};
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::lifespan_cases::{
    close_database, lifespan_inputs, open_seeded_database, run_shutdown,
    startup_database_environment,
};
use super::support::{
    detached_startup, environment_map, execute_sql, load_config, provision, refused_port,
    set_general_settings,
};
use crate::lifespan::LifespanInputs;
use crate::lifespan::ports::{ServeAddress, ServeApp};
use crate::lifespan::production::ProductionStartup;
use crate::lifespan::started::Started;
use crate::lifespan::startup;
use betterlite_server::server::listener::ListenerOptions;

const CONFIG: &str = "
general_settings:
  master_key: sk-config-master
  disable_model_info_refresh: true
  use_x_forwarded_for: true
  store_model_in_db: true
model_list:
  - model_name: fast
    litellm_params:
      model: openai/gpt-4o
";

const UPDATE: &str = "/config/field/update";
const FLAGS: &str = "/update/ui_settings";
const FLAG: &str = r#"{"forward_client_headers_to_llm_api":true}"#;

const FIRST: &str = "10.0.0.1";
const SECOND: &str = "10.0.0.2";
const PLUGINS: &str = "/api/plugins";
const CALLBACKS: &str = "/get/config/callbacks";
const REDIS: &str = "/coordination_redis/settings";
const ENABLE: &str =
    r#"{"field_name":"store_model_in_db","field_value":true,"config_type":"general_settings"}"#;
const DISABLE: &str =
    r#"{"field_name":"store_model_in_db","field_value":false,"config_type":"general_settings"}"#;

pub(crate) struct Gateway {
    pub(crate) router: Router,
    pub(crate) started: Started,
    launch: LifespanInputs,
    startup: Arc<ProductionStartup>,
    fixture: PostgresFixture,
    directory: TempDir,
}

impl Gateway {
    async fn start(yaml: &str, extra: &[(&str, &str)]) -> Self {
        Self::with_database(provision().await, yaml, extra).await
    }

    async fn with_database(fixture: PostgresFixture, yaml: &str, extra: &[(&str, &str)]) -> Self {
        let mut tasks = JoinSet::new();
        tasks.spawn_blocking(TempDir::new);
        let directory = tasks.join_next().await.unwrap().unwrap().unwrap();
        let file = directory.path().join("config.yaml");
        fs::write(&file, yaml).await.unwrap();
        let mut env = startup_database_environment(&fixture);
        env.extend(environment_map(extra));
        env.insert("CONFIG_FILE_PATH".to_owned(), file.display().to_string());
        env.insert(LOCAL_MODEL_COST_MAP_ENV.to_owned(), "True".to_owned());
        let config = load_config("", &[]);
        let startup = Arc::new(detached_startup());
        let mut launch = lifespan_inputs(config, env, Arc::<ProductionStartup>::clone(&startup));
        let startup::Startup { chat, started } =
            Box::pin(startup::start(&mut launch)).await.unwrap();
        let app = ServeApp {
            listener: ListenerOptions::default(),
            config: launch.config.clone(),
            chat,
            startup: started.outputs(),
        };
        let inputs = app.inputs(ServeAddress {
            host: &launch.host,
            port: launch.port,
        });
        let router = Box::pin(application_from_startup(inputs)).await.unwrap();
        Self {
            router,
            started,
            launch,
            startup,
            fixture,
            directory,
        }
    }

    pub(crate) async fn stop(self) {
        drop(self.router);
        let events = &self.started.model_sync.spend_leases.events;
        events.get().unwrap().stop().await;
        run_shutdown(&self.launch, self.started).await;
        self.fixture.close_async().await.unwrap();
        let mut tasks = JoinSet::new();
        tasks.spawn_blocking(move || self.directory.close());
        tasks.join_next().await.unwrap().unwrap().unwrap();
    }

    async fn request(&self, from: &str, path: &str, payload: &str, status: StatusCode) -> Bytes {
        let method = match path {
            FLAGS => Method::PATCH,
            GET_ALLOWED_IPS_PATH | PLUGINS | GET_UI_SETTINGS_PATH | CALLBACKS => Method::GET,
            REDIS if payload.is_empty() => Method::GET,
            _ => Method::POST,
        };
        let request = Request::builder()
            .method(method)
            .uri(path)
            .extension(ConnectInfo(SocketAddr::from(([10, 0, 0, 3], 5000))))
            .header(header::AUTHORIZATION, "Bearer sk-config-master")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-forwarded-for", from)
            .body(Body::from(payload.to_owned()))
            .unwrap();
        let call = self.router.clone().oneshot(request);
        let response = timeout(Duration::from_secs(5), call)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), status, "{from} {path}");
        to_bytes(response.into_body(), 0x0001_0000).await.unwrap()
    }

    async fn disabled(&self) {
        let body = self
            .request(FIRST, FLAGS, FLAG, StatusCode::INTERNAL_SERVER_ERROR)
            .await;
        assert!(from_utf8(&body).unwrap().contains("STORE_MODEL_IN_DB"));
    }

    pub(crate) async fn ui_settings(&self) -> JsonValue {
        let body = self
            .request(FIRST, GET_UI_SETTINGS_PATH, "", StatusCode::OK)
            .await;
        serde_json::from_slice(&body).unwrap()
    }

    pub(crate) async fn set_general_row(&self, row: &str) {
        let db = &self.started.database.as_ref().unwrap().store;
        set_general_settings(db, row).await;
    }

    pub(crate) async fn with_db_allowlist() -> Self {
        let app = Self::start(CONFIG, &[]).await;
        app.set_general_row(r#"{"allowed_ips":["10.0.0.1"]}"#).await;
        let overlay = &app.started.config_sync.shared.config_overlay;
        overlay.reload_config().await.unwrap();
        app
    }

    pub(crate) async fn update_with_allowlist(&self, allowed: &str) {
        let row = format!(r#"{{"allowed_ips":["{allowed}"]}}"#);
        self.set_general_row(&row).await;
        let update = r#"{"field_name":"max_parallel_requests","field_value":5,"config_type":"general_settings"}"#;
        self.request(FIRST, UPDATE, update, StatusCode::OK).await;
    }

    pub(crate) async fn check_ip_policy(&self, allowed: &str, blocked: &str) {
        self.request(blocked, CALLBACKS, "", StatusCode::FORBIDDEN)
            .await;
        self.request(allowed, PLUGINS, "", StatusCode::OK).await;
    }

    pub(crate) async fn plugin_reload(url: &str, pending: &str) -> Self {
        let yaml = CONFIG.replace(
            "general_settings:",
            &format!("general_settings:\n  plugins:\n    - name: docs\n      url: {url}"),
        );
        let app = Self::start(&yaml, &[]).await;
        let db = &app.started.database.as_ref().unwrap().store;
        set_general_settings(db, r#"{"litellm_key_header_name":"x-current"}"#).await;
        app.started
            .config_sync
            .shared
            .config_overlay
            .reload_config()
            .await
            .unwrap();
        set_general_settings(db, r#"{"litellm_key_header_name":"os.environ/HEADER"}"#).await;
        let insert = r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES ('environment_variables', '{"header":"x-live"}')"#;
        execute_sql(db, insert, &[]).await;
        fs::write(app.directory.path().join("config.yaml"), pending)
            .await
            .unwrap();
        app
    }
}

async fn save_settings(started: &Started) {
    let sync = &started.config_sync.shared;
    let database = OwnedConfigDatabase {
        store: Arc::clone(&started.database.as_ref().unwrap().store),
        cipher: Arc::clone(&sync.cipher),
        config_cache: Arc::clone(&sync.config_cache),
        config_ttl_seconds: sync.config_ttl_seconds,
        publisher: RedisParamChangePublisher { cache: None },
    };
    let general = serde_json::from_str(r#"{"supported_db_objects":["models"]}"#).unwrap();
    let router = serde_json::from_str(r#"{"routing_strategy":"least-busy"}"#).unwrap();
    let settings =
        serde_json::from_str(r#"{"websearch_interception_params":{"enabled":true}}"#).unwrap();
    database
        .insert_config(&[
            ("general_settings".to_owned(), general),
            ("router_settings".to_owned(), router),
            ("litellm_settings".to_owned(), settings),
        ])
        .await
        .unwrap();
}

async fn has_websearch(started: &Started) -> bool {
    callbacks(&started.proxy_logging)
        .await
        .iter()
        .any(|callback| callback.class_name() == "WebSearchInterceptionLogger")
}

#[tokio::test]
async fn oneshot_lifespan_publishes_applied_router_and_explicit_search_reloads() {
    let app = Gateway::start(CONFIG, &[]).await;
    let started = &app.started;
    save_settings(started).await;
    let deployments = &started.model_sync.sync_port;
    deployments.add_deployment().await;
    let applied = deployments.router_settings().unwrap();
    assert_eq!(
        applied.values.get("routing_strategy"),
        Some(&JsonValue::from("least-busy"))
    );
    assert!(!has_websearch(started).await);
    let reload = started.config_sync.shared.search_reload.as_ref().unwrap();
    reload.reload(SearchKind::WebSearch).await.unwrap();
    assert!(has_websearch(started).await);
    app.stop().await;
}

#[tokio::test]
async fn oneshot_yaml_storage_preserves_both_addresses_through_the_live_overlay() {
    let app = Gateway::start(CONFIG, &[]).await;
    assert!(
        !app.launch
            .config
            .sections
            .model_public_settings
            .store_model_in_db
    );
    let add = ADD_ALLOWED_IP_PATH;
    let get = GET_ALLOWED_IPS_PATH;
    let first = r#"{"ip":"10.0.0.1"}"#;
    let second = r#"{"ip":"10.0.0.2"}"#;
    app.request(FIRST, add, first, StatusCode::OK).await;
    app.request(FIRST, add, second, StatusCode::OK).await;
    let both = app.request(FIRST, get, "", StatusCode::OK).await;
    let saved: BTreeMap<String, Vec<String>> = serde_json::from_slice(&both).unwrap();
    assert_eq!(&saved["data"], &[FIRST, SECOND]);
    app.request(SECOND, DELETE_ALLOWED_IP_PATH, first, StatusCode::OK)
        .await;
    app.request(FIRST, get, "", StatusCode::FORBIDDEN).await;
    let remaining = app.request(SECOND, get, "", StatusCode::OK).await;
    let list: BTreeMap<String, Vec<String>> = serde_json::from_slice(&remaining).unwrap();
    assert_eq!(&list["data"], &[SECOND]);
    let overlay = &app.started.config_sync.shared.config_overlay;
    let reloaded = overlay.reload_config().await.unwrap();
    let general = &reloaded.values["general_settings"];
    let ips = general.get("allowed_ips").unwrap().as_array().unwrap();
    assert_eq!(ips, &[JsonValue::from(SECOND)]);
    app.stop().await;
}

#[tokio::test]
async fn oneshot_reload_stops_trusting_forwarded_ips_when_yaml_removes_the_flag() {
    let app = Gateway::with_db_allowlist().await;
    let overlay = &app.started.config_sync.shared.config_overlay;
    app.request(FIRST, PLUGINS, "", StatusCode::OK).await;
    let yaml = CONFIG.replace("  use_x_forwarded_for: true\n", "");
    fs::write(app.directory.path().join("config.yaml"), yaml)
        .await
        .unwrap();
    overlay.reload_config().await.unwrap();
    app.request(FIRST, PLUGINS, "", StatusCode::FORBIDDEN).await;
    app.stop().await;
}

#[tokio::test]
async fn oneshot_reload_removes_the_yaml_allowlist() {
    let yaml = CONFIG.replace(
        "general_settings:",
        "general_settings:\n  allowed_ips: [10.0.0.1]",
    );
    let app = Gateway::start(&yaml, &[]).await;
    app.request(SECOND, PLUGINS, "", StatusCode::FORBIDDEN)
        .await;
    fs::write(app.directory.path().join("config.yaml"), CONFIG)
        .await
        .unwrap();
    let overlay = &app.started.config_sync.shared.config_overlay;
    overlay.reload_config().await.unwrap();
    app.request(SECOND, PLUGINS, "", StatusCode::OK).await;
    app.stop().await;
}

#[tokio::test]
async fn oneshot_field_edits_and_reloads_publish_other_pods_ip_changes() {
    let app = Gateway::start(CONFIG, &[]).await;
    let db = &app.started.database.as_ref().unwrap().store;
    let overlay = &app.started.config_sync.shared.config_overlay;
    set_general_settings(db, r#"{"allowed_ips":["10.0.0.1","10.0.0.2"]}"#).await;
    overlay.reload_config().await.unwrap();
    app.request(FIRST, PLUGINS, "", StatusCode::OK).await;
    app.request("10.0.0.3", PLUGINS, "", StatusCode::FORBIDDEN)
        .await;
    app.update_with_allowlist(SECOND).await;
    app.request(FIRST, PLUGINS, "", StatusCode::FORBIDDEN).await;
    app.request(SECOND, PLUGINS, "", StatusCode::OK).await;
    set_general_settings(
        db,
        r#"{"allowed_ips":["10.0.0.1"],"max_parallel_requests":5}"#,
    )
    .await;
    let delete = r#"{"field_name":"max_parallel_requests","config_type":"general_settings"}"#;
    app.request(SECOND, "/config/field/delete", delete, StatusCode::OK)
        .await;
    app.request(SECOND, PLUGINS, "", StatusCode::FORBIDDEN)
        .await;
    app.request(FIRST, PLUGINS, "", StatusCode::OK).await;
    set_general_settings(db, r#"{"allowed_ips":["10.0.0.2"]}"#).await;
    overlay.reload_config().await.unwrap();
    app.request(FIRST, PLUGINS, "", StatusCode::FORBIDDEN).await;
    app.request(SECOND, PLUGINS, "", StatusCode::OK).await;
    app.stop().await;
}

#[rstest]
#[case::overlaid_environment("", "environment_variables:\n  STORE_MODEL_IN_DB: \"True\"\n")]
#[case::storage_reference(
    "",
    "environment_variables:\n  STORE_MODEL_IN_DB: os.environ/ENABLE_STORAGE\n"
)]
#[case::text_flag("", "environment_variables:\n  STORE_MODEL_IN_DB: \"yes\"\n")]
#[case::general_reference("  store_model_in_db: os.environ/ENABLE_STORAGE\n", "")]
#[tokio::test]
async fn oneshot_yaml_environment_enables_ui_writes_with_a_database(
    #[case] general: &str,
    #[case] environment: &str,
) {
    let base = CONFIG.replace("  store_model_in_db: true\n", general);
    let yaml = format!("{base}{environment}");
    let app = Gateway::start(&yaml, &[("ENABLE_STORAGE", "1")]).await;
    assert!(app.started.database.is_some());
    app.request(FIRST, FLAGS, FLAG, StatusCode::OK).await;
    app.stop().await;
}

#[rstest]
#[case::process_disables("False", "True", false)]
#[case::process_enables("True", "False", true)]
#[tokio::test]
async fn oneshot_storage_reference_uses_the_process_environment(
    #[case] process: &str,
    #[case] overlay: &str,
    #[case] enabled: bool,
) {
    let base = CONFIG.replace(
        "store_model_in_db: true",
        "store_model_in_db: os.environ/ENABLE_STORAGE",
    );
    let yaml = format!("{base}environment_variables:\n  ENABLE_STORAGE: \"{overlay}\"\n");
    let app = Gateway::start(&yaml, &[("ENABLE_STORAGE", process)]).await;
    assert!(app.started.database.is_some());
    assert_eq!(&app.launch.environment["ENABLE_STORAGE"], overlay);
    if enabled {
        app.request(FIRST, FLAGS, FLAG, StatusCode::OK).await;
    } else {
        app.disabled().await;
    }
    app.stop().await;
}

#[rstest]
#[case::enable("True", "False", true)]
#[case::disable("False", "True", false)]
#[tokio::test]
async fn oneshot_exports_storage_reference_before_reading_the_running_flag(
    #[case] referenced: &str,
    #[case] original: &str,
    #[case] enabled: bool,
) {
    let base = CONFIG.replace("  store_model_in_db: true\n", "");
    let yaml = format!(
        "{base}environment_variables:\n  ENABLE_STORAGE: \"{original}\"\n  STORE_MODEL_IN_DB: os.environ/ENABLE_STORAGE\n"
    );
    let env = [
        ("ENABLE_STORAGE", referenced),
        ("STORE_MODEL_IN_DB", original),
    ];
    let app = Gateway::start(&yaml, &env).await;
    assert!(app.started.database.is_some());
    assert_eq!(&app.launch.environment["STORE_MODEL_IN_DB"], referenced);
    if enabled {
        app.request(FIRST, FLAGS, FLAG, StatusCode::OK).await;
    } else {
        app.disabled().await;
    }
    app.stop().await;
}

#[rstest]
#[case::absent("", false)]
#[case::empty("general_settings: {}\n", false)]
#[case::plugins_only(
    "general_settings:\n  plugins: [{name: docs, url: 'http://plugin.test'}]\n",
    true
)]
#[tokio::test]
async fn oneshot_auth_and_database_use_the_exported_key_only_for_populated_settings(
    #[case] general: &str,
    #[case] use_export: bool,
) {
    let accepted = "sk-config-master";
    let rejected = "sk-file-master";
    let (process, file) = if use_export {
        (rejected, accepted)
    } else {
        (accepted, rejected)
    };
    let yaml =
        format!("model_list: []\n{general}environment_variables:\n  LITELLM_MASTER_KEY: {file}\n");
    let app = Gateway::start(&yaml, &[("LITELLM_MASTER_KEY", process)]).await;
    let cached = app.startup.master_key.lock().unwrap().clone().unwrap();
    assert_eq!(cached.expose_secret(), accepted);
    app.request(FIRST, PLUGINS, "", StatusCode::OK).await;
    let request = Request::get(PLUGINS)
        .header(header::AUTHORIZATION, format!("Bearer {rejected}"))
        .body(Body::empty())
        .unwrap();
    let response = app.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    app.stop().await;
}

#[tokio::test]
async fn oneshot_server_uses_the_exported_master_key_when_general_omits_it() {
    let base = CONFIG.replace("  master_key: sk-config-master\n", "");
    let yaml =
        format!("{base}environment_variables:\n  LITELLM_MASTER_KEY: os.environ/ADMIN_KEY\n");
    let env = [
        ("ADMIN_KEY", "sk-config-master"),
        ("LITELLM_MASTER_KEY", "sk-process"),
    ];
    let app = Gateway::start(&yaml, &env).await;
    assert!(app.launch.config.general_settings.master_key.is_some());
    app.request(FIRST, PLUGINS, "", StatusCode::OK).await;
    app.stop().await;
}

#[tokio::test]
async fn oneshot_settings_cipher_uses_the_exported_salt() {
    let yaml =
        format!("{CONFIG}environment_variables:\n  LITELLM_SALT_KEY: os.environ/ADMIN_SALT\n");
    let app = Gateway::start(
        &yaml,
        &[("ADMIN_SALT", "fixture-salt"), ("LITELLM_SALT_KEY", "old")],
    )
    .await;
    let cipher = &app.started.config_sync.shared.cipher;
    let key = cipher.settings.signing_key.as_ref().unwrap();
    assert_eq!(key.expose_secret(), "fixture-salt");
    app.stop().await;
}

#[tokio::test]
async fn oneshot_file_cannot_change_its_own_config_source() {
    let yaml = format!("{CONFIG}environment_variables:\n  LITELLM_CONFIG_BUCKET_NAME: later\n");
    let app = Gateway::start(&yaml, &[]).await;
    assert_eq!(
        app.launch
            .environment
            .get("LITELLM_CONFIG_BUCKET_NAME")
            .map(String::as_str),
        Some("later")
    );
    let overlay = &app.started.config_sync.shared.config_overlay;
    overlay.reload_config().await.unwrap_err();
    app.stop().await;
}

#[tokio::test]
async fn oneshot_storage_bootstraps_from_the_existing_general_row() {
    let fixture = provision().await;
    let opened = open_seeded_database(&startup_database_environment(&fixture)).await;
    set_general_settings(&opened.handle.store, r#"{"store_model_in_db":true}"#).await;
    close_database(opened).await;
    let yaml = CONFIG.replace("  store_model_in_db: true\n", "");
    let app = Gateway::with_database(fixture, &yaml, &[]).await;
    app.request(FIRST, FLAGS, FLAG, StatusCode::OK).await;
    app.stop().await;
}

#[tokio::test]
async fn oneshot_file_flags_use_process_references_until_the_next_reload() {
    let base = CONFIG.replace("  use_x_forwarded_for: true", "  use_x_forwarded_for: os.environ/TRUST_PROXY\n  allowed_ips: [10.0.0.1]\n  allow_public_health_readiness_details: os.environ/DETAILS");
    let yaml =
        format!("{base}environment_variables:\n  TRUST_PROXY: \"False\"\n  DETAILS: \"True\"\n");
    let app = Gateway::start(&yaml, &[("TRUST_PROXY", "True"), ("DETAILS", "False")]).await;
    assert!(
        !app.launch
            .config
            .sections
            .health_readiness
            .allow_public_details
    );
    app.request(FIRST, PLUGINS, "", StatusCode::OK).await;
    let overlay = &app.started.config_sync.shared.config_overlay;
    fs::write(app.directory.path().join("config.yaml"), base)
        .await
        .unwrap();
    let reload = overlay.reload_config().await.unwrap();
    let general = &reload.values["general_settings"];
    assert_eq!(
        general.get("allow_public_health_readiness_details"),
        Some(&JsonValue::Bool(true))
    );
    app.request(FIRST, PLUGINS, "", StatusCode::FORBIDDEN).await;
    app.stop().await;
}

#[tokio::test]
async fn oneshot_coordination_redis_ownership_follows_file_reloads() {
    let app = Gateway::start(CONFIG, &[]).await;
    let overlay = &app.started.config_sync.shared.config_overlay;
    let change = r#"{"settings":{"host":"replacement"}}"#;
    let yaml = CONFIG.replace(
        "general_settings:",
        "general_settings:\n  coordination_redis: {host: configured}",
    );
    let file = app.directory.path().join("config.yaml");
    fs::write(&file, yaml).await.unwrap();
    overlay.reload_config().await.unwrap();
    app.request(FIRST, REDIS, change, StatusCode::BAD_REQUEST)
        .await;
    fs::write(&file, CONFIG).await.unwrap();
    overlay.reload_config().await.unwrap();
    app.request(FIRST, REDIS, change, StatusCode::OK).await;
    app.stop().await;
}

async fn vault_server() -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let enabled = routing::get(|| async { r#"{"data":{"data":{"key":"True"}}}"# });
    let vault = Router::new()
        .route("/v1/secret/data/STORE_MODEL_IN_DB", enabled.clone())
        .route(
            "/v1/secret/data/LITELLM_ENABLE_PTU_COST_ATTRIBUTION",
            enabled,
        )
        .route(
            "/v1/secret/data/REDIS_HOST",
            routing::get(|| async { r#"{"data":{"data":{"key":"127.0.0.1"}}}"# }),
        )
        .route(
            "/v1/secret/data/CACHE_HOST",
            routing::get(|| async { r#"{"data":{"data":{"key":"cache.internal"}}}"# }),
        );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, vault).await.unwrap() });
    (address, tasks)
}

async fn vault_override(app: &Gateway) -> JoinSet<()> {
    let (address, tasks) = vault_server().await;
    let payload = format!(r#"{{"vault_addr":"{address}","vault_token":"unused"}}"#);
    app.request(FIRST, vault_config_routes::PATH, &payload, StatusCode::OK)
        .await;
    tasks
}

#[tokio::test]
async fn oneshot_ui_reads_uncached_ptu_flag_after_vault_override() {
    let app = Gateway::start(CONFIG, &[]).await;
    let key = PTU_COST_ATTRIBUTION_SETTING;
    let before = app.ui_settings().await;
    assert_eq!(before["values"][key], JsonValue::Bool(false));
    assert_eq!(before["source"][key], "default");
    let mut tasks = vault_override(&app).await;
    let after = app.ui_settings().await;
    assert_eq!(after["values"][key], JsonValue::Bool(true));
    assert_eq!(after["source"][key], "config");
    app.stop().await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn oneshot_coordination_source_reads_the_boot_vault() {
    let (address, mut tasks) = vault_server().await;
    let yaml = CONFIG.replace(
        "  store_model_in_db: true",
        "  store_model_in_db: true
  key_management_system: hashicorp_vault
  key_management_settings:
    hosted_keys: [REDIS_HOST]",
    );
    let refused = refused_port();
    let port = refused.address.port().to_string();
    let env = [
        ("HCP_VAULT_ADDR", address.as_str()),
        ("HCP_VAULT_TOKEN", "unused"),
        ("REDIS_PORT", port.as_str()),
    ];
    let app = Gateway::start(&yaml, &env).await;
    assert!(!app.launch.environment.contains_key("REDIS_HOST"));
    let body = app.request(FIRST, REDIS, "", StatusCode::OK).await;
    let settings: JsonValue = serde_json::from_slice(&body).unwrap();
    assert_eq!(settings["source"], "environment");
    app.stop().await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn oneshot_coordination_source_reads_an_uncached_vault_host_after_mount() {
    let app = Gateway::start(CONFIG, &[]).await;
    assert!(!app.launch.environment.contains_key("REDIS_HOST"));
    let before = app.request(FIRST, REDIS, "", StatusCode::OK).await;
    let original: JsonValue = serde_json::from_slice(&before).unwrap();
    assert_eq!(original["source"], JsonValue::Null);
    let mut tasks = vault_override(&app).await;
    let after = app.request(FIRST, REDIS, "", StatusCode::OK).await;
    let updated: JsonValue = serde_json::from_slice(&after).unwrap();
    assert_eq!(updated["source"], "environment");
    app.stop().await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn oneshot_coordination_redis_saves_a_vault_only_host() {
    let app = Gateway::start(CONFIG, &[]).await;
    assert!(!app.launch.environment.contains_key("CACHE_HOST"));
    let payload = r#"{"settings":{"host":"os.environ/CACHE_HOST"}}"#;
    app.request(FIRST, REDIS, payload, StatusCode::BAD_REQUEST)
        .await;
    let mut tasks = vault_override(&app).await;
    app.request(FIRST, REDIS, payload, StatusCode::OK).await;
    let body = app.request(FIRST, REDIS, "", StatusCode::OK).await;
    let saved: JsonValue = serde_json::from_slice(&body).unwrap();
    assert_eq!(saved["values"]["host"], "os.environ/CACHE_HOST");
    app.stop().await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn oneshot_vault_only_storage_flag_enables_ui_writes_with_a_database() {
    let (address, mut tasks) = vault_server().await;
    let yaml = CONFIG.replace(
        "  store_model_in_db: true\n",
        "  key_management_system: hashicorp_vault
  key_management_settings:
    access_mode: read_only
    hosted_keys: [STORE_MODEL_IN_DB]
",
    );
    let env = [
        ("HCP_VAULT_ADDR", address.as_str()),
        ("HCP_VAULT_TOKEN", "unused"),
    ];
    let app = Gateway::start(&yaml, &env).await;
    assert!(app.started.database.is_some());
    assert!(!app.launch.environment.contains_key("STORE_MODEL_IN_DB"));
    app.request(FIRST, FLAGS, FLAG, StatusCode::OK).await;
    app.stop().await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn oneshot_storage_changes_only_when_deployment_sync_applies_the_row() {
    let base = CONFIG.replace("  store_model_in_db: true\n", "");
    let yaml = format!(
        "{base}  - model_name: fast\n    litellm_params:\n      model: openai/gpt-4o-mini\nlitellm_settings:\n  sse_keepalive_ping_interval_seconds: 7\n"
    );
    let app = Gateway::start(&yaml, &[]).await;
    let live = &app.started.config_sync.shared.live_config;
    let sync = &app.started.model_sync.sync_port;
    app.request(FIRST, UPDATE, ENABLE, StatusCode::OK).await;
    assert!(live.lock().await.store_model_in_db_enabled());
    app.disabled().await;
    sync.add_deployment().await;
    app.request(FIRST, FLAGS, FLAG, StatusCode::OK).await;
    app.request(FIRST, UPDATE, DISABLE, StatusCode::OK).await;
    app.request(FIRST, FLAGS, FLAG, StatusCode::OK).await;
    sync.add_deployment().await;
    let held = live.lock().await;
    app.disabled().await;
    drop(held);
    app.stop().await;
}

// Yield with the lock held so sync queues first, then immediately queue the next reader behind it.
async fn queued_reader(live: &Mutex<ProxyConfigState>) -> MutexGuard<'_, ProxyConfigState> {
    loop {
        let guard = live.lock().await;
        if !guard.store_model_in_db {
            return guard;
        }
        yield_now().await;
        drop(guard);
    }
}

#[tokio::test]
async fn oneshot_storage_guard_changes_before_the_next_config_operation() {
    let base = CONFIG.replace("  store_model_in_db: true\n", "");
    let app = Gateway::start(&base, &[]).await;
    let live = &app.started.config_sync.shared.live_config;
    let sync = &app.started.model_sync.sync_port;
    app.request(FIRST, UPDATE, ENABLE, StatusCode::OK).await;
    sync.add_deployment().await;
    app.request(FIRST, FLAGS, FLAG, StatusCode::OK).await;
    app.request(FIRST, UPDATE, DISABLE, StatusCode::OK).await;
    assert!(live.lock().await.store_model_in_db);
    let race = select(Box::pin(queued_reader(live)), sync.add_deployment());
    let Either::Left((held, pending_sync)) = timeout(Duration::from_secs(10), race).await.unwrap()
    else {
        panic!("sync finished before the queued reader acquired the live config");
    };
    app.disabled().await;
    drop(held);
    pending_sync.await;
    app.stop().await;
}

mod finops;

// proxy_server.py:6053-6061,7951-7961 reads the flag last published by general settings.
#[tokio::test]
async fn reload_keeps_storage_disabled() {
    let yaml = CONFIG.replace("  store_model_in_db: true\n", "");
    let app = Gateway::start(&yaml, &[("STORE_MODEL_IN_DB", "true")]).await;
    let shared = &app.started.config_sync.shared;
    assert!(shared.live_config.lock().await.store_model_in_db);
    app.set_general_row(r#"{"store_model_in_db":false,"max_parallel_requests":37}"#)
        .await;
    app.started.model_sync.sync_port.add_deployment().await;
    let live = shared.live_config.lock().await;
    assert!(live.general_settings.get("max_parallel_requests").is_some());
    assert!(!live.store_model_in_db);
    drop(live);
    let loaded = shared.config_overlay.reload_config().await.unwrap();
    let general = &loaded.values["general_settings"];
    assert!(general.get("max_parallel_requests").is_none());
    assert!(!shared.live_config.lock().await.store_model_in_db);
    app.stop().await;
}

#[rstest]
#[case::process_only(true, "")]
#[case::yaml_export(true, "environment_variables:\n  ADMIN_KEY: sk-later\n")]
#[case::storage_disabled(false, "")]
#[tokio::test]
async fn oneshot_field_info_keeps_the_declared_master_key(
    #[case] storage: bool,
    #[case] exports: &str,
) {
    let app = start_with_key_reference(storage, exports).await;
    assert_declared_master_key(&app).await;
    app.stop().await;
}

#[tokio::test]
async fn oneshot_field_info_keeps_the_reference_when_startup_reload_fails() {
    // The file loads from disk before its bucket export makes every reconciliation read fail.
    let exports = "environment_variables:\n  LITELLM_CONFIG_BUCKET_NAME: later\n";
    let app = start_with_key_reference(true, exports).await;
    assert_declared_master_key(&app).await;
    let overlay = &app.started.config_sync.shared.config_overlay;
    overlay.reload_config().await.unwrap_err();
    app.stop().await;
}

async fn start_with_key_reference(storage: bool, exports: &str) -> Gateway {
    let base = CONFIG
        .replace("sk-config-master", "os.environ/ADMIN_KEY")
        .replace(
            "store_model_in_db: true",
            &format!("store_model_in_db: {storage}"),
        );
    let yaml = format!("{base}{exports}");
    let app = Gateway::start(&yaml, &[("ADMIN_KEY", "sk-config-master")]).await;
    assert!(app.started.database.is_some());
    let live = app.started.config_sync.shared.live_config.lock().await;
    assert_eq!(live.store_model_in_db, storage);
    assert_eq!(
        live.general_settings
            .get("master_key")
            .and_then(JsonValue::as_str),
        Some("sk-config-master")
    );
    drop(live);
    app
}

async fn assert_declared_master_key(app: &Gateway) {
    let reference = "os.environ/ADMIN_KEY";
    let settings = &app.started.proxy_config.general_settings;
    assert!(
        matches!(settings.resolution("master_key"), Resolution::Config(raw) if raw == reference)
    );
    assert_eq!(
        settings.get("master_key").and_then(JsonValue::as_str),
        Some("sk-config-master")
    );
    let request = Request::get("/config/field/info?field_name=master_key")
        .header(header::AUTHORIZATION, "Bearer sk-config-master")
        .body(Body::empty())
        .unwrap();
    let response = app.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let info: JsonValue = serde_json::from_slice(&body).unwrap();
    assert_eq!(info["field_value"], reference);
    assert_eq!(info["source"], "config");
    assert_eq!(info["editable"], JsonValue::Bool(false));
    assert!(!from_utf8(&body).unwrap().contains("sk-config-master"));
}

#[rstest]
#[case::database_only("")]
#[case::overrides_yaml("environment_variables:\n  TRUST_PROXY: \"False\"\n")]
#[tokio::test]
async fn oneshot_database_environment_resolves_forwarded_ips(#[case] exports: &str) {
    let fixture = provision().await;
    let opened = open_seeded_database(&startup_database_environment(&fixture)).await;
    let insert = r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES ('environment_variables', '{"TRUST_PROXY":"True"}')"#;
    execute_sql(&opened.handle.store, insert, &[]).await;
    close_database(opened).await;
    let base = CONFIG.replace(
        "use_x_forwarded_for: true",
        "use_x_forwarded_for: os.environ/TRUST_PROXY\n  allowed_ips: [10.0.0.1]",
    );
    let yaml = format!("{base}{exports}");
    let app = Gateway::with_database(fixture, &yaml, &[]).await;
    app.request(FIRST, PLUGINS, "", StatusCode::OK).await;
    app.request(SECOND, PLUGINS, "", StatusCode::FORBIDDEN)
        .await;
    app.stop().await;
}

#[rstest]
#[case::enabled("", true)]
#[case::disabled("environment_variables:\n  ENABLE_STORAGE: \"off\"\n", false)]
#[case::empty("environment_variables:\n  ENABLE_STORAGE: \"\"\n", false)]
#[tokio::test]
async fn oneshot_storage_reference_is_boolean_after_deployment_sync(
    #[case] exports: &str,
    #[case] enabled: bool,
) {
    let fixture = provision().await;
    let opened = open_seeded_database(&startup_database_environment(&fixture)).await;
    set_general_settings(&opened.handle.store, r#"{"store_model_in_db":true}"#).await;
    close_database(opened).await;
    let base = CONFIG.replace(
        "store_model_in_db: true",
        "store_model_in_db: os.environ/ENABLE_STORAGE",
    );
    let yaml = format!("{base}{exports}");
    let app = Gateway::with_database(fixture, &yaml, &[("ENABLE_STORAGE", "1")]).await;
    app.request(FIRST, FLAGS, FLAG, StatusCode::OK).await;
    app.started.model_sync.sync_port.add_deployment().await;
    let live = app.started.config_sync.shared.live_config.lock().await;
    assert_eq!(
        live.general_settings.get("store_model_in_db"),
        Some(&JsonValue::Bool(enabled))
    );
    drop(live);
    if enabled {
        app.request(FIRST, FLAGS, FLAG, StatusCode::OK).await;
    } else {
        app.disabled().await;
    }
    app.stop().await;
}

#[tokio::test]
async fn oneshot_invalid_storage_reference_does_not_replace_the_live_flag() {
    let base = CONFIG.replace(
        "store_model_in_db: true",
        "store_model_in_db: os.environ/ENABLE_STORAGE",
    );
    let yaml = format!("{base}environment_variables:\n  ENABLE_STORAGE: invalid\n");
    let app = Gateway::start(&yaml, &[("ENABLE_STORAGE", "1")]).await;
    let shared = &app.started.config_sync.shared;
    shared.config_overlay.reload_config().await.unwrap_err();
    let live = shared.live_config.lock().await;
    assert_eq!(
        live.general_settings.get("store_model_in_db"),
        Some(&JsonValue::Bool(true))
    );
    drop(live);
    app.request(FIRST, FLAGS, FLAG, StatusCode::OK).await;
    app.stop().await;
}
