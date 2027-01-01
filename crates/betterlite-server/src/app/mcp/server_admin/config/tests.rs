#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as _;
use std::future::pending;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::settings_store::Resolution;
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_core::environment_validation::config_args::MAX_CONFIG_BYTES;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    GroupAppend, PublicGroupConfigWriter as _,
};
use betterlite_server_mcp::mcp::server_admin::ports::{ConfigStore as _, StoredConfig};
use betterlite_server_mcp::proxy_config_state::database::postgres::{
    READ_CONFIG_SQL, decode_section_values,
};
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_fields::ports::{ConfigFieldRowError, ConfigFieldRows};
use betterlite_server_ops::config_fields::rows::TableConfigFieldRows;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use futures_util::FutureExt as _;
use futures_util::future::join;
use rstest::rstest;
use tempfile::tempdir;
use tokio::fs;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use super::{ProxyConfig, check_file_size, read_values, stage};
use crate::app::agents::api::config_file::mcp::track_edit;
use crate::app::agents::api::config_file::tests::held;
use crate::app::agents::api::group_writer::SettingsGroupWriter;
use crate::app::agents::api::public_groups::PublicAgentGroups;
use crate::app::mcp::server_admin::tests::{CREATE, PUBLIC, SERVER, config, send};
use crate::routes::tests::{executor_and_shared, router, state_for};
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;

const PUBLISH: &str = r#"{"mcp_server_ids":["docs","docs"]}"#;
const FILE_CONFIG: &str = "general_settings: {master_key: os.environ/PROXY_KEY}\n\
    litellm_settings: {drop_params: true, public_mcp_servers: [docs]}\n\
    mcp_servers: {docs: {server_id: docs, transport: http, url: 'http://127.0.0.1:1/mcp'}}\n";

fn publication_state(
    store: Arc<PostgresStore>,
    rows: Option<Arc<dyn ConfigFieldRows>>,
) -> Arc<ServerState> {
    let routed = RoutedStores::writer_only(store);
    let loaded = config();
    let (executor, mut shared) =
        executor_and_shared(&loaded, BTreeMap::new(), Some(routed.clone()));
    shared.mcp_registry.attach_database(routed).unwrap();
    if let Some(reader) = rows {
        let settings = Arc::get_mut(&mut shared.general_settings).unwrap();
        settings.state.database.as_mut().unwrap().rows = reader;
    }
    let mut proxy = ProxyConfigState::new(PathBuf::new(), true);
    proxy.snapshot = serde_json::from_str(
        r#"{"environment_variables":{"KEEP":"changed"},"litellm_settings":null}"#,
    )
    .unwrap();
    shared.proxy_config = Arc::new(proxy);
    Arc::new(ServerState::new(
        &loaded,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

#[tokio::test]
async fn publication_persists_only_the_list_and_updates_the_shared_registry() {
    let db = AgentDatabase::start().await;
    db.run(
        r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES
        ('environment_variables', '{"KEEP":"original"}'),
        ('litellm_settings', '{"unrelated":true}')"#,
    )
    .await;
    let store = Arc::new(db.store());
    let state = publication_state(Arc::clone(&store), None);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    send(&app, "POST", PUBLIC, PUBLISH, StatusCode::ACCEPTED).await;
    let registry = &state.shared.mcp_registry.servers;
    assert_eq!(registry.read().await.public_mcp_servers(), ["docs", "docs"]);
    assert_saved_rows(&store).await;
    db.close().await;
}

#[tokio::test]
async fn clearing_twice_overrides_an_intervening_database_publication() {
    let db = AgentDatabase::start().await;
    let store = Arc::new(db.store());
    let state = publication_state(Arc::clone(&store), None);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let clear = r#"{"mcp_server_ids":[]}"#;
    send(&app, "POST", PUBLIC, clear, StatusCode::ACCEPTED).await;
    db.run(
        r#"UPDATE "LiteLLM_Config" SET param_value = '{"public_mcp_servers":["docs"],"drop_params":true}'
        WHERE param_name = 'litellm_settings'"#,
    )
    .await;
    send(&app, "POST", PUBLIC, clear, StatusCode::ACCEPTED).await;
    assert_cleared(&store, &state).await;
    db.close().await;
}

struct PausedRead {
    rows: TableConfigFieldRows,
    reads: AtomicUsize,
    loaded: Notify,
    resume: Notify,
}

#[async_trait]
impl ConfigFieldRows for PausedRead {
    async fn config_param(&self, name: &str) -> Result<Option<JsonValue>, ConfigFieldRowError> {
        let position = self.reads.fetch_add(1, Ordering::SeqCst);
        let row = self.rows.config_param(name).await?;
        if position == 0 {
            self.loaded.notify_one();
            self.resume.notified().await;
        }
        Ok(row)
    }
}

#[tokio::test]
async fn overlapping_clears_reload_after_an_intervening_publication() {
    let db = AgentDatabase::start().await;
    db.run(
        r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES
        ('litellm_settings', '{"public_mcp_servers":[]}')"#,
    )
    .await;
    let store = Arc::new(db.store());
    let gate = Arc::new(PausedRead {
        rows: TableConfigFieldRows {
            stores: RoutedStores::writer_only(Arc::clone(&store)),
        },
        reads: AtomicUsize::new(0),
        loaded: Notify::new(),
        resume: Notify::new(),
    });
    let state = publication_state(Arc::clone(&store), Some(Arc::<PausedRead>::clone(&gate)));
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let clear = r#"{"mcp_server_ids":[]}"#;
    let first = send(&app, "POST", PUBLIC, clear, StatusCode::ACCEPTED);
    let overlap = async {
        timeout(Duration::from_secs(10), gate.loaded.notified())
            .await
            .unwrap();
        db.run(r#"UPDATE "LiteLLM_Config" SET param_value = '{"public_mcp_servers":["docs"],"drop_params":true}'
            WHERE param_name = 'litellm_settings'"#).await;
        let mut second = pin!(send(&app, "POST", PUBLIC, clear, StatusCode::ACCEPTED));
        assert!(second.as_mut().now_or_never().is_none());
        assert_eq!(gate.reads.load(Ordering::SeqCst), 1);
        gate.resume.notify_one();
        second.await
    };
    tokio::join!(first, overlap);
    assert_eq!(gate.reads.load(Ordering::SeqCst), 2);
    assert_cleared(&store, &state).await;
    db.close().await;
}

async fn assert_cleared(store: &PostgresStore, state: &ServerState) {
    let client = store.session().await.unwrap();
    let row = client
        .query_one(READ_CONFIG_SQL, &[&"litellm_settings"])
        .await
        .unwrap();
    let saved = decode_section_values(Section::LitellmSettings, &row.get::<_, String>(0)).unwrap();
    let expected: StoredConfig =
        serde_json::from_str(r#"{"drop_params":true,"public_mcp_servers":[]}"#).unwrap();
    assert_eq!(saved, expected);
    drop(client);
    let live = state.shared.config_sync.live_config.lock().await;
    assert_eq!(
        live.litellm_settings.resolution("public_mcp_servers"),
        Resolution::Db(&JsonValue::Array(Vec::new()))
    );
    assert_eq!(live.litellm_settings.resolved(), expected);
    assert_eq!(
        live.snapshot["litellm_settings"],
        serde_json::to_value(expected).unwrap()
    );
    drop(live);
    assert!(
        state
            .shared
            .mcp_registry
            .servers
            .read()
            .await
            .public_mcp_servers()
            .is_empty()
    );
}

struct Reload(Poll<Result<ConfigWithBaseline, ConfigOverlayPortError>>);

#[async_trait]
impl ConfigOverlayPort for Reload {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        match &self.0 {
            Poll::Ready(result) => result.clone(),
            Poll::Pending => pending().await,
        }
    }

    async fn serve_pass_through_endpoints(
        &self,
        _db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        Err(ConfigOverlayPortError::PassThrough)
    }
}

#[rstest]
#[case::unavailable(ConfigOverlayPortError::DatabaseUnavailable, ErrorKind::NotConnected)]
#[case::reload(ConfigOverlayPortError::Reload, ErrorKind::Other)]
#[case::pass_through(ConfigOverlayPortError::PassThrough, ErrorKind::Other)]
#[tokio::test]
async fn publication_uses_the_overlay_and_propagates_reload_failure(
    #[case] failure: ConfigOverlayPortError,
    #[case] kind: ErrorKind,
) {
    let state = state_for(&config());
    let loaded: StoredConfig =
        serde_json::from_str(r#"{"litellm_settings":{"public_mcp_servers":["docs"]}}"#).unwrap();
    let snapshot = ConfigWithBaseline::with_baseline(loaded.clone(), loaded.clone());
    let mut port = ProxyConfig {
        proxy: Arc::clone(&state.shared.proxy_config),
        live: Arc::clone(&state.shared.config_sync.live_config),
        overlay: Arc::new(Reload(Poll::Ready(Ok(snapshot)))),
        database: None,
    };
    assert_eq!(port.get_config().await.unwrap(), loaded);
    port.overlay = Arc::new(Reload(Poll::Ready(Err(failure))));
    let error = port.get_config().await.unwrap_err();
    let cause = error
        .source()
        .unwrap()
        .downcast_ref::<serde_json::Error>()
        .unwrap();
    assert_eq!(cause.io_error_kind(), Some(kind));
    assert_eq!(
        cause
            .source()
            .unwrap()
            .downcast_ref::<ConfigOverlayPortError>(),
        Some(&failure)
    );
}

#[derive(Clone, Copy, Debug)]
enum BrokenRow {
    Offline,
    Failed,
    Malformed,
}

#[async_trait]
impl ConfigFieldRows for BrokenRow {
    async fn config_param(&self, _name: &str) -> Result<Option<JsonValue>, ConfigFieldRowError> {
        match self {
            Self::Offline => Err(ConfigFieldRowError::Unavailable),
            Self::Failed => Err(ConfigFieldRowError::Read),
            Self::Malformed => Ok(Some(JsonValue::Bool(true))),
        }
    }
}

#[rstest]
#[case::offline(BrokenRow::Offline)]
#[case::failed(BrokenRow::Failed)]
#[case::malformed(BrokenRow::Malformed)]
#[tokio::test]
async fn storage_failures_are_distinct_from_malformed_settings(#[case] row: BrokenRow) {
    let db = AgentDatabase::start().await;
    let state = publication_state(Arc::new(db.store()), Some(Arc::new(row)));
    let port = ProxyConfig {
        proxy: Arc::clone(&state.shared.proxy_config),
        live: Arc::clone(&state.shared.config_sync.live_config),
        overlay: Arc::clone(&state.shared.config_sync.config_overlay),
        database: state.shared.general_settings.state.database.clone(),
    };
    let error = port.get_config().await.unwrap_err();
    assert_row_error(row, &error);
    db.close().await;
}

fn assert_row_error(row: BrokenRow, error: &ConfigStateError) {
    match row {
        BrokenRow::Malformed => assert!(matches!(
            error,
            ConfigStateError::InvalidStoredSection {
                section: "litellm_settings"
            }
        )),
        BrokenRow::Offline | BrokenRow::Failed => {
            let cause = error
                .source()
                .unwrap()
                .downcast_ref::<serde_json::Error>()
                .unwrap();
            let source = cause
                .source()
                .unwrap()
                .downcast_ref::<ConfigFieldRowError>()
                .unwrap();
            assert!(matches!(
                (row, cause.io_error_kind(), source),
                (
                    BrokenRow::Offline,
                    Some(ErrorKind::NotConnected),
                    ConfigFieldRowError::Unavailable
                ) | (
                    BrokenRow::Failed,
                    Some(ErrorKind::Other),
                    ConfigFieldRowError::Read
                )
            ));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_config_reload_returns_408_through_key_auth() {
    let loaded = config();
    let (executor, mut shared) = executor_and_shared(&loaded, BTreeMap::new(), None);
    shared.config_sync.config_overlay = Arc::new(Reload(Poll::Pending));
    let state = Arc::new(ServerState::new(
        &loaded,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let app = router(state, Router::new(), Router::new());
    let request = send(&app, "POST", PUBLIC, PUBLISH, StatusCode::REQUEST_TIMEOUT);
    let body = timeout(Duration::from_secs(31), request).await.unwrap();
    assert!(str::from_utf8(&body).unwrap().contains("request timed out"));
}

async fn assert_saved_rows(store: &PostgresStore) {
    let client = store.session().await.unwrap();
    let row = client
        .query_one(READ_CONFIG_SQL, &[&"litellm_settings"])
        .await
        .unwrap();
    let saved = decode_section_values(Section::LitellmSettings, &row.get::<_, String>(0)).unwrap();
    let expected: StoredConfig =
        serde_json::from_str(r#"{"unrelated":true,"public_mcp_servers":["docs","docs"]}"#).unwrap();
    assert_eq!(saved, expected);
    let env = client
        .query_one(READ_CONFIG_SQL, &[&"environment_variables"])
        .await
        .unwrap();
    let vars =
        decode_section_values(Section::EnvironmentVariables, &env.get::<_, String>(0)).unwrap();
    assert_eq!(vars["KEEP"].as_str(), Some("original"));
}

#[rstest]
#[case::root("proxy.yaml")]
#[case::included("child.yaml")]
#[tokio::test]
async fn publication_reads_the_config_at_the_byte_limit_only(#[case] name: &str) {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    let target = folder.path().join(name);
    let mut remaining = usize::try_from(MAX_CONFIG_BYTES).unwrap();
    if target != path {
        let root = "include: [first.yaml, child.yaml]\n";
        let first = "include: [child.yaml]\nlitellm_settings: {}\n";
        fs::write(&path, root).await.unwrap();
        fs::write(folder.path().join("first.yaml"), first)
            .await
            .unwrap();
        remaining = remaining
            .checked_sub(root.len())
            .unwrap()
            .checked_sub(first.len())
            .unwrap();
    }
    let mut source = b"model_list: []\n# ".to_vec();
    source.resize(remaining, b'x');
    fs::write(&target, &source).await.unwrap();
    let values = values_at(&path).await.unwrap();
    assert_eq!(values["model_list"], JsonValue::Array(Vec::new()));
    source.push(b'x');
    fs::write(&target, source).await.unwrap();
    let error = values_at(&path).await.unwrap_err();
    assert!(
        matches!(error, ConfigStateError::WriteConfigFile { path: failed, source: cause }
        if failed == target && cause.kind() == ErrorKind::FileTooLarge)
    );
}

#[tokio::test]
async fn publication_merges_two_includes_and_reloads_the_root() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    fs::write(&path, "include: [first.yaml, second.yaml]")
        .await
        .unwrap();
    fs::write(folder.path().join("first.yaml"), "model_list: []")
        .await
        .unwrap();
    fs::write(
        folder.path().join("second.yaml"),
        "litellm_settings: {drop_params: true}",
    )
    .await
    .unwrap();
    let state = publication_file_state(path.clone());
    let app = router(state, Router::new(), Router::new());
    let clear = r#"{"mcp_server_ids":[]}"#;
    send(&app, "POST", PUBLIC, clear, StatusCode::ACCEPTED).await;
    let text = fs::read_to_string(&path).await.unwrap();
    assert!(!text.contains("include"));
    let saved = values_at(&path).await.unwrap();
    assert_eq!(saved["model_list"], JsonValue::Array(Vec::new()));
    assert_eq!(
        saved["litellm_settings"]["drop_params"],
        JsonValue::Bool(true)
    );
    assert_eq!(
        saved["litellm_settings"]["public_mcp_servers"],
        JsonValue::Array(Vec::new())
    );
}

#[tokio::test]
async fn expanded_includes_leave_the_original_root_reloadable() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    let root = "include: [first.yaml, second.yaml]\n";
    let first = format!("model_list: [{}last]\n", "a,".repeat(1024));
    let mut second = b"model_list:\n  - ".to_vec();
    let remaining = usize::try_from(MAX_CONFIG_BYTES)
        .unwrap()
        .checked_sub(root.len())
        .unwrap()
        .checked_sub(first.len())
        .unwrap();
    second.resize(remaining, b'x');
    fs::write(&path, root).await.unwrap();
    fs::write(folder.path().join("first.yaml"), first)
        .await
        .unwrap();
    fs::write(folder.path().join("second.yaml"), second)
        .await
        .unwrap();
    let initial = values_at(&path).await.unwrap();
    assert_eq!(initial["model_list"].as_array().unwrap().len(), 1026);
    let state = publication_file_state(path.clone());
    let app = router(state, Router::new(), Router::new());
    send(
        &app,
        "POST",
        PUBLIC,
        r#"{"mcp_server_ids":[]}"#,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_eq!(fs::read_to_string(&path).await.unwrap(), root);
    assert_eq!(values_at(&path).await.unwrap(), initial);
}

#[test]
fn serialized_root_at_the_limit_is_writable() {
    let path = PathBuf::from("proxy.yaml");
    let mut values = StoredConfig::new();
    let limit = usize::try_from(MAX_CONFIG_BYTES).unwrap();
    // serde_saphyr adds more bytes around a long scalar than around a one-character one
    values.insert("padding".to_owned(), JsonValue::String("x".repeat(limit)));
    let overhead = serde_saphyr::to_string(&values)
        .unwrap()
        .len()
        .checked_sub(limit)
        .unwrap();
    let padding = "x".repeat(limit.checked_sub(overhead).unwrap());
    values.insert("padding".to_owned(), JsonValue::String(padding));
    assert_eq!(
        u64::try_from(serde_saphyr::to_string(&values).unwrap().len()).unwrap(),
        MAX_CONFIG_BYTES
    );
    check_file_size(&path, &values).unwrap();
}

#[tokio::test]
async fn publication_refuses_to_write_an_oversized_root() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    let mut source = b"environment_variables:\n  PADDING: ".to_vec();
    source.resize(usize::try_from(MAX_CONFIG_BYTES).unwrap(), b'x');
    fs::write(&path, &source).await.unwrap();
    assert!(
        values_at(&path)
            .await
            .unwrap()
            .contains_key("environment_variables")
    );
    let state = publication_file_state(path.clone());
    let registry = &state.shared.mcp_registry.servers;
    registry
        .write()
        .await
        .set_public_mcp_servers(vec!["docs".to_owned()]);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let clear = r#"{"mcp_server_ids":[]}"#;
    let body = send(
        &app,
        "POST",
        PUBLIC,
        clear,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    let detail: BTreeMap<String, String> = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        detail["detail"],
        format!("the config file {} could not be written", path.display())
    );
    assert_eq!(fs::read(path).await.unwrap(), source);
    assert_eq!(registry.read().await.public_mcp_servers(), ["docs"]);
}

#[rstest]
#[case::root(None)]
#[case::public_mcp_servers(Some("litellm_settings: {public_mcp_servers: [old]}"))]
#[case::mcp_servers(Some("mcp_servers: {}"))]
#[case::litellm_settings(Some("litellm_settings: {drop_params: false}"))]
#[case::general_settings(Some("general_settings: {store_model_in_db: true}"))]
#[tokio::test]
async fn publication_keeps_unresolved_secrets_in_the_file(#[case] root: Option<&str>) {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    let child = folder.path().join("child.yaml");
    if let Some(settings) = root {
        fs::write(&path, format!("include: [child.yaml]\n{settings}"))
            .await
            .unwrap();
        fs::write(&child, FILE_CONFIG).await.unwrap();
    } else {
        fs::write(&path, FILE_CONFIG).await.unwrap();
    }
    let initial: StoredConfig = serde_saphyr::from_str(FILE_CONFIG).unwrap();
    assert_eq!(values_at(&path).await.unwrap(), initial);
    let state = publication_file_state(path.clone());
    state
        .shared
        .mcp_registry
        .load_servers_from_config(&initial["mcp_servers"], None)
        .await
        .unwrap();
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let clear = r#"{"mcp_server_ids":[]}"#;
    send(&app, "POST", PUBLIC, clear, StatusCode::ACCEPTED).await;
    assert_publication_file(&path, "[]").await;
    send(&app, "POST", PUBLIC, PUBLISH, StatusCode::ACCEPTED).await;
    assert_publication_file(&path, "[docs, docs]").await;
    if root.is_some() {
        assert_eq!(fs::read_to_string(child).await.unwrap(), FILE_CONFIG);
    }
    let live = state.shared.config_sync.live_config.lock().await;
    assert_eq!(
        live.snapshot["general_settings"]["master_key"].as_str(),
        Some("sk-mcp-master")
    );
}

async fn assert_publication_file(path: &Path, list: &str) {
    let text = fs::read_to_string(path).await.unwrap();
    assert!(text.contains("os.environ/PROXY_KEY"));
    assert!(!text.contains("sk-mcp-master"));
    let saved: StoredConfig = serde_saphyr::from_str(&text).unwrap();
    let expected: StoredConfig =
        serde_saphyr::from_str(&FILE_CONFIG.replace("[docs]", list)).unwrap();
    assert_eq!(saved, expected);
    assert_eq!(values_at(path).await.unwrap(), expected);
}

fn publication_file_state(path: PathBuf) -> Arc<ServerState> {
    let lookup = BTreeMap::from([
        ("PROXY_KEY".to_owned(), "sk-mcp-master".to_owned()),
        ("LITELLM_SALT_KEY".to_owned(), "test-salt".to_owned()),
    ]);
    let loader = ConfigLoader { lookup };
    let proxy_config = loader.load(FILE_CONFIG).unwrap();
    let (executor, mut shared) = executor_and_shared(&proxy_config, loader.lookup, None);
    let mut proxy = ProxyConfigState::new(path, false);
    proxy.snapshot = serde_json::from_str(
        r#"{"general_settings":{"master_key":"sk-mcp-master"},"litellm_settings":{"public_mcp_servers":["docs"]}}"#,
    )
    .unwrap();
    shared.proxy_config = Arc::new(proxy);
    Arc::new(ServerState::new(
        &proxy_config,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

async fn tracked_save(
    state: &ServerState,
    port: &Arc<ProxyConfig>,
    values: StoredConfig,
) -> Result<(), ConfigStateError> {
    let store = Arc::clone(port);
    track_edit(&state.shared.http.tracker, async move {
        store.save_config(values).await
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn file_save_preserves_the_proxy_snapshot_without_a_database() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    let mut proxy = ProxyConfigState::new(path.clone(), true);
    let yaml = "model_list: []\nlitellm_settings: {drop_params: true}\n";
    let original: StoredConfig = serde_saphyr::from_str(yaml).unwrap();
    proxy.replace_snapshot(&original);
    let state = state_for(&config());
    let port = Arc::new(ProxyConfig {
        proxy: Arc::new(proxy),
        live: Arc::clone(&state.shared.config_sync.live_config),
        overlay: Arc::clone(&state.shared.config_sync.config_overlay),
        database: None,
    });
    let initial = port.get_config().await.unwrap();
    assert_eq!(initial, original);
    let live = port.live.lock().await;
    assert_eq!(stage(&live).snapshot(), original);
    drop(live);
    let missing = tracked_save(&state, &port, initial).await.unwrap_err();
    assert!(missing.to_string().contains("public_mcp_servers"));
    let snapshot: StoredConfig = serde_json::from_str(
        r#"{"model_list":[],"litellm_settings":{"drop_params":true,"public_mcp_servers":[]}}"#,
    )
    .unwrap();
    let save = || tracked_save(&state, &port, snapshot.clone());
    let absent = save().await.unwrap_err();
    assert!(matches!(absent, ConfigStateError::WriteConfigFile { .. }));
    assert!(!fs::try_exists(&path).await.unwrap());
    fs::write(&path, yaml).await.unwrap();
    save().await.unwrap();
    assert_eq!(port.get_config().await.unwrap(), snapshot);
    assert_eq!(
        state.shared.config_sync.live_config.lock().await.snapshot(),
        snapshot
    );
    let text = fs::read_to_string(path).await.unwrap();
    assert_eq!(
        serde_saphyr::from_str::<StoredConfig>(&text).unwrap(),
        snapshot
    );
}

// both file-backed publications edit the file under its exclusive lock, so neither list is lost
#[tokio::test]
async fn agent_and_mcp_publications_at_once_keep_both_lists_in_the_file() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    fs::write(&path, FILE_CONFIG).await.unwrap();
    let state = publication_file_state(path.clone());
    let port = Arc::new(ProxyConfig {
        proxy: Arc::clone(&state.shared.proxy_config),
        live: Arc::clone(&state.shared.config_sync.live_config),
        overlay: Arc::clone(&state.shared.config_sync.config_overlay),
        database: None,
    });
    let agents = SettingsGroupWriter {
        shared: Arc::clone(&state.shared),
        order: Arc::default(),
    };
    port.get_config().await.unwrap();
    let first = names_listed(&["docs", "docs"]);
    let groups = vec![String::from("agent-1")];
    let (published, made_public) = join(
        tracked_save(&state, &port, first),
        agents.save_public_groups(groups, Arc::new(PublicAgentGroups::default())),
    )
    .await;
    published.unwrap();
    made_public.unwrap();
    assert_lists(&path, &["docs", "docs"], &["agent-1"]).await;
    let regrouped = vec![String::from("agent-2")];
    let (regrouped_saved, cleared) = join(
        agents.save_public_groups(regrouped, Arc::new(PublicAgentGroups::default())),
        tracked_save(&state, &port, names_listed(&[])),
    )
    .await;
    regrouped_saved.unwrap();
    cleared.unwrap();
    assert_lists(&path, &[], &["agent-2"]).await;
}

// the save waits on the file's lock in a blocking task, so the live config stays free for other settings operations
#[tokio::test]
async fn a_save_waiting_on_the_file_lock_leaves_the_live_config_free() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    fs::write(&path, FILE_CONFIG).await.unwrap();
    let state = publication_file_state(path.clone());
    let live = Arc::clone(&state.shared.config_sync.live_config);
    let port = Arc::new(ProxyConfig {
        proxy: Arc::clone(&state.shared.proxy_config),
        live: Arc::clone(&live),
        overlay: Arc::clone(&state.shared.config_sync.config_overlay),
        database: None,
    });
    port.get_config().await.unwrap();
    let holder = held(&path).await;
    let mut saving = Box::pin(tracked_save(&state, &port, names_listed(&[])));
    assert!(saving.as_mut().now_or_never().is_none());
    sleep(Duration::from_millis(50)).await;
    assert!(saving.as_mut().now_or_never().is_none());
    drop(live.try_lock().unwrap());
    holder.release().await;
    timeout(Duration::from_secs(10), saving)
        .await
        .unwrap()
        .unwrap();
    let saved = values_at(&path).await.unwrap();
    assert_eq!(
        saved["litellm_settings"]["public_mcp_servers"],
        JsonValue::Array(Vec::new())
    );
}

// read_values blocks on the file, so the async tests read it on a blocking worker
async fn values_at(path: &Path) -> Result<StoredConfig, ConfigStateError> {
    let target = path.to_path_buf();
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || read_values(&target));
    tasks.join_next().await.unwrap().unwrap()
}

// two proxies on one file, each with its own running list, append at once and the file keeps both agents
#[tokio::test]
async fn two_single_agent_publications_at_once_keep_both_agents_in_the_file() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    fs::write(&path, FILE_CONFIG).await.unwrap();
    let state = publication_file_state(path.clone());
    let first = SettingsGroupWriter {
        shared: Arc::clone(&state.shared),
        order: Arc::default(),
    };
    let second = SettingsGroupWriter {
        shared: Arc::clone(&state.shared),
        order: Arc::default(),
    };
    let (first_groups, second_groups) =
        (PublicAgentGroups::default(), PublicAgentGroups::default());
    let appending = |id: &str| GroupAppend {
        agent_id: id.to_owned(),
        known_ids: BTreeSet::from([id.to_owned()]),
    };
    let (appended_one, appended_two) = join(
        first.append_public_group(appending("agent-1"), Arc::new(first_groups.clone())),
        second.append_public_group(appending("agent-2"), Arc::new(second_groups)),
    )
    .await;
    appended_one.unwrap().unwrap();
    appended_two.unwrap().unwrap();
    let saved = values_at(&path).await.unwrap();
    let listed = saved["litellm_settings"]["public_agent_groups"].clone();
    let mut names: Vec<String> = serde_json::from_value(listed).unwrap();
    names.sort();
    assert_eq!(names, ["agent-1", "agent-2"]);
    let again = first
        .append_public_group(appending("agent-2"), Arc::new(first_groups))
        .await
        .unwrap();
    assert_eq!(again, None);
    assert_eq!(values_at(&path).await.unwrap(), saved);
}

fn names_listed(servers: &[&str]) -> StoredConfig {
    let listed = servers
        .iter()
        .map(|server| JsonValue::String((*server).to_owned()))
        .collect();
    let settings = BTreeMap::from([(String::from("public_mcp_servers"), JsonValue::Array(listed))]);
    StoredConfig::from([(
        String::from("litellm_settings"),
        JsonValue::Object(settings.into_iter().collect()),
    )])
}

async fn assert_lists(path: &Path, servers: &[&str], groups: &[&str]) {
    let saved = values_at(path).await.unwrap();
    let settings = &saved["litellm_settings"];
    assert_eq!(
        settings["public_mcp_servers"],
        JsonValue::from(servers.to_vec())
    );
    assert_eq!(
        settings["public_agent_groups"],
        JsonValue::from(groups.to_vec())
    );
}

#[tokio::test]
async fn disconnect_after_file_write_still_updates_live_config_and_registry() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    fs::write(&path, FILE_CONFIG).await.unwrap();
    let state = publication_file_state(path.clone());
    let registry = &state.shared.mcp_registry.servers;
    registry
        .write()
        .await
        .set_public_mcp_servers(vec!["docs".to_owned()]);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    // Readers let validation run but keep the handler from completing the registry update.
    let reader = registry.read().await;
    let clear = r#"{"mcp_server_ids":[]}"#;
    let mut request = Box::pin(send(&app, "POST", PUBLIC, clear, StatusCode::ACCEPTED));
    let limit = Duration::from_secs(10);
    timeout(limit, async {
        while !file_is_cleared(&fs::read_to_string(&path).await.unwrap()) {
            assert!(request.as_mut().now_or_never().is_none());
        }
    })
    .await
    .unwrap();
    drop(request);
    drop(reader);
    let tracker = &state.shared.http.tracker;
    state.shared.shutdown.start_shutdown();
    tracker.close();
    timeout(limit, tracker.wait()).await.unwrap();
    let live = state.shared.config_sync.live_config.lock().await.snapshot();
    assert_eq!(
        live["litellm_settings"]["public_mcp_servers"],
        JsonValue::Array(Vec::new())
    );
    assert!(registry.read().await.public_mcp_servers().is_empty());
}

fn file_is_cleared(text: &str) -> bool {
    let Ok(values) = serde_saphyr::from_str::<StoredConfig>(text) else {
        return false;
    };
    values
        .get("litellm_settings")
        .and_then(|row| row.get("public_mcp_servers"))
        == Some(&JsonValue::Array(Vec::new()))
}

#[tokio::test]
async fn disconnect_while_waiting_for_the_file_cancels_the_mcp_save() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    fs::write(&path, FILE_CONFIG).await.unwrap();
    let state = publication_file_state(path.clone());
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let holder = held(&path).await;
    let clear = r#"{"mcp_server_ids":[]}"#;
    let request = send(&app, "POST", PUBLIC, clear, StatusCode::ACCEPTED);
    assert!(timeout(Duration::from_millis(100), request).await.is_err());
    holder.release().await;
    let tracker = &state.shared.http.tracker;
    state.shared.shutdown.start_shutdown();
    tracker.close();
    timeout(Duration::from_secs(10), tracker.wait())
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(path).await.unwrap(), FILE_CONFIG);
}
