#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::sections::settings::{DbRow, JsonValue, Section};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_mcp::proxy_config_state::database::{ConfigStateDatabase, SectionWrite};
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_spend::cost_settings_routes::port::{
    ConfigOverlayPort as _, ConfigOverlayPortError, ConfigSnapshot, LitellmSettingUpdate,
};
use futures_util::FutureExt as _;
use rstest::rstest;
use tempfile::tempdir;
use tokio::fs::try_exists;
use tokio::sync::{Mutex, Notify};
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::reconcile::apply_saved_snapshot;
use super::{CapturingDatabase, LiveCostInputs, LiveCostSettings, LiveSettingPublisher};
use crate::config_overlay_port::ConfigOverlayPort as SharedOverlayPort;
use crate::config_overlay_port::ConfigOverlayPortError as OverlayFailure;
use crate::config_overlay_port::runtime_overrides::RuntimeOverrides;
use crate::settings_api::fixtures::settings;
use crate::settings_api::routes;
use crate::settings_services::keys::SettingKey;
use crate::settings_services::ports::LitellmSettingPublisher as _;
use crate::settings_services::tests::support::{RecordingDatabase, events, parse_json, recording};
use crate::signup_defaults_routes::testing::{Fixture, Observations};

const MARGIN_KEY: &str = "cost_margin_config";
const MARGIN_PATH: &str = "/config/cost_margin_config";
const SWITCH_KEY: &str = "block_requests_for_models_without_pricing";
const SWITCH_PATH: &str = "/config/block_requests_for_models_without_pricing";

struct Setup {
    overrides: Arc<RuntimeOverrides>,
    config: Arc<Mutex<ProxyConfigState>>,
    database: Option<Arc<dyn ConfigStateDatabase>>,
    overlay: Arc<Fixture>,
    environment: BTreeMap<String, String>,
    startup: bool,
}

impl Setup {
    fn new() -> Self {
        Self {
            overrides: Arc::new(RuntimeOverrides::default()),
            config: Arc::new(Mutex::new(ProxyConfigState::new(
                PathBuf::from("unused"),
                true,
            ))),
            database: None,
            overlay: Arc::new(Fixture::default()),
            environment: BTreeMap::new(),
            startup: false,
        }
    }

    fn cost(&self) -> LiveCostSettings {
        let overlay: Arc<dyn SharedOverlayPort> = Arc::<Fixture>::clone(&self.overlay);
        LiveCostSettings {
            inputs: LiveCostInputs {
                overrides: Arc::clone(&self.overrides),
                config: Arc::clone(&self.config),
                database: self.database.clone(),
                overlay,
                environment: self.environment.clone(),
                block_unpriced: self.startup,
            },
        }
    }
}

struct GatedDatabase {
    inner: Arc<RecordingDatabase>,
    reached: Arc<Notify>,
    release: Arc<Notify>,
    after_commit: bool,
    gate_done: AtomicBool,
}

#[async_trait]
impl ConfigStateDatabase for GatedDatabase {
    fn seal_environment(
        &self,
        values: &BTreeMap<String, JsonValue>,
    ) -> Result<BTreeMap<String, JsonValue>, ConfigStateError> {
        self.inner.seal_environment(values)
    }

    async fn merge_section(
        &self,
        write: &SectionWrite,
    ) -> Result<Option<BTreeMap<String, JsonValue>>, ConfigStateError> {
        if self.gate_done.swap(true, Ordering::AcqRel) {
            return self.inner.merge_section(write).await;
        }
        if self.after_commit {
            let written = self.inner.merge_section(write).await?;
            self.reached.notify_one();
            self.release.notified().await;
            return Ok(written);
        }
        self.reached.notify_one();
        self.release.notified().await;
        self.inner.merge_section(write).await
    }

    async fn insert_config(&self, rows: &[(String, JsonValue)]) -> Result<(), ConfigStateError> {
        self.inner.insert_config(rows).await
    }

    async fn merge_environment_variables(
        &self,
        _sealed: &BTreeMap<String, JsonValue>,
        _deleted: &BTreeSet<String>,
    ) -> Result<(), ConfigStateError> {
        Ok(())
    }
}

fn gated_setup(after_commit: bool) -> (Setup, Arc<RecordingDatabase>, Arc<Notify>, Arc<Notify>) {
    let recorded_events = events();
    let recorded = Arc::new(RecordingDatabase::new(&recorded_events));
    let reached = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let database: Arc<dyn ConfigStateDatabase> = Arc::new(GatedDatabase {
        inner: Arc::clone(&recorded),
        reached: Arc::clone(&reached),
        release: Arc::clone(&release),
        after_commit,
        gate_done: AtomicBool::new(false),
    });
    let mut setup = Setup::new();
    setup.database = Some(database);
    (setup, recorded, reached, release)
}

type EnvironmentCall = (BTreeMap<String, JsonValue>, BTreeSet<String>);

#[derive(Default)]
struct ProbeDatabase {
    inserted: SyncMutex<Vec<(String, JsonValue)>>,
    environment: SyncMutex<Vec<EnvironmentCall>>,
}

#[async_trait]
impl ConfigStateDatabase for ProbeDatabase {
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
        Ok(Some(write.changed.clone()))
    }

    async fn insert_config(&self, rows: &[(String, JsonValue)]) -> Result<(), ConfigStateError> {
        self.inserted.lock().unwrap().extend(rows.iter().cloned());
        Ok(())
    }

    async fn merge_environment_variables(
        &self,
        sealed: &BTreeMap<String, JsonValue>,
        deleted: &BTreeSet<String>,
    ) -> Result<(), ConfigStateError> {
        self.environment
            .lock()
            .unwrap()
            .push((sealed.clone(), deleted.clone()));
        Ok(())
    }
}

fn fixture_with(
    config: BTreeMap<String, JsonValue>,
    failure: Option<OverlayFailure>,
) -> Arc<Fixture> {
    Arc::new(Fixture {
        config,
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        failure,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    })
}

fn entries(raw: &str) -> BTreeMap<String, JsonValue> {
    let JsonValue::Object(entries) = parse_json(raw) else {
        panic!("a snapshot is a JSON object");
    };
    entries.into_iter().collect()
}

fn route_request(method: &str, path: &str, body: Body) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .extension(master_caller())
        .body(body)
        .unwrap()
}

async fn send_request(router: &Router, request: Request<Body>) -> (StatusCode, JsonValue) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice::<JsonValue>(&bytes).unwrap();
    (status, body)
}

#[test]
fn live_effects_publish_setting_lands_in_runtime_overrides() {
    let setup = Setup::new();
    let live = setup.cost();
    let value = parse_json(r#"{"openai": 1.2}"#);
    live.publish_setting(LitellmSettingUpdate {
        key: MARGIN_KEY,
        value: value.clone(),
    });
    assert_eq!(setup.overrides.get(MARGIN_KEY), Some(value));
}

#[rstest]
#[case::startup_off(false)]
#[case::startup_on(true)]
fn live_effects_block_unpriced_uses_startup_without_a_stored_value(#[case] startup: bool) {
    let mut setup = Setup::new();
    setup.startup = startup;
    assert_eq!(setup.cost().block_unpriced(), startup);
}

#[test]
fn live_effects_block_unpriced_reads_a_stored_true_flag() {
    let mut setup = Setup::new();
    setup.startup = false;
    setup.overrides.set(SWITCH_KEY, JsonValue::Bool(true));
    assert!(setup.cost().block_unpriced());
}

#[test]
fn live_effects_block_unpriced_reads_a_stored_false_flag() {
    let mut setup = Setup::new();
    setup.startup = true;
    setup.overrides.set(SWITCH_KEY, JsonValue::Bool(false));
    assert!(!setup.cost().block_unpriced());
}

#[test]
fn live_effects_block_unpriced_refused_value_keeps_startup_flag() {
    let mut setup = Setup::new();
    setup.startup = true;
    setup
        .overrides
        .set(SWITCH_KEY, JsonValue::String("yes".to_owned()));
    assert!(setup.cost().block_unpriced());
}

#[test]
fn live_effects_block_unpriced_reads_environment_reference() {
    let mut setup = Setup::new();
    setup
        .environment
        .insert("PRICING_BLOCK".to_owned(), "true".to_owned());
    setup.overrides.set(
        SWITCH_KEY,
        JsonValue::String("os.environ/PRICING_BLOCK".to_owned()),
    );
    assert!(setup.cost().block_unpriced());
}

#[test]
fn live_effects_database_connected_follows_database_presence() {
    let setup = Setup::new();
    assert!(!setup.cost().database_connected());
    let recorded_events = events();
    let database: Arc<dyn ConfigStateDatabase> = Arc::new(RecordingDatabase::new(&recorded_events));
    let mut backed = Setup::new();
    backed.database = Some(database);
    assert!(backed.cost().database_connected());
}

#[tokio::test]
async fn live_effects_store_model_in_db_follows_live_state() {
    let setup = Setup::new();
    let live = setup.cost();
    assert!(live.store_model_in_db().await);
    setup.config.lock().await.store_model_in_db = false;
    assert!(!live.store_model_in_db().await);
    setup
        .config
        .lock()
        .await
        .general_settings
        .insert("store_model_in_db", JsonValue::Bool(true))
        .unwrap();
    assert!(live.store_model_in_db().await);
}

#[tokio::test]
async fn live_effects_save_config_refuses_file_fallback() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("config.yaml");
    let mut setup = Setup::new();
    setup.config.lock().await.config_file_path.clone_from(&path);
    let mut snapshot = ConfigSnapshot {
        values: entries(r#"{"litellm_settings":{"cost_margin_config":{"openai":0.5}}}"#),
        baseline: Some(BTreeMap::new()),
    };
    let original = snapshot.clone();
    let missing = setup.cost().save_config(&mut snapshot).await.unwrap_err();
    assert_eq!(missing, ConfigOverlayPortError::Save);
    let recorded_events = events();
    setup.database = Some(Arc::new(RecordingDatabase::new(&recorded_events)));
    let live = setup.cost();
    assert!(live.store_model_in_db().await);
    setup.config.lock().await.store_model_in_db = false;
    let disabled = live.save_config(&mut snapshot).await.unwrap_err();
    assert_eq!(disabled, ConfigOverlayPortError::Save);
    assert_eq!(snapshot, original);
    assert!(recording(&recorded_events).is_empty());
    assert!(!try_exists(path).await.unwrap());
}

#[tokio::test]
async fn live_effects_save_config_excludes_environment_variables() {
    let mut setup = Setup::new();
    let probe = Arc::new(ProbeDatabase::default());
    setup.database = Some(Arc::<ProbeDatabase>::clone(&probe));
    let mut snapshot = ConfigSnapshot {
        values: entries(r#"{"environment_variables":{"KEY":"value"}}"#),
        baseline: Some(BTreeMap::new()),
    };
    setup.cost().save_config(&mut snapshot).await.unwrap();
    assert!(probe.inserted.lock().unwrap().is_empty());
    assert!(probe.environment.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_effects_save_config_writes_section_and_returns_new_baseline() {
    let recorded_events = events();
    let recorded = Arc::new(RecordingDatabase::new(&recorded_events));
    let database: Arc<dyn ConfigStateDatabase> = Arc::<RecordingDatabase>::clone(&recorded);
    let mut setup = Setup::new();
    setup.database = Some(database);
    let live = setup.cost();
    let old_section = entries(r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.1}}}"#);
    let new_values = entries(r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.5}}}"#);
    let mut snapshot = ConfigSnapshot {
        values: new_values.clone(),
        baseline: Some(old_section),
    };
    live.save_config(&mut snapshot).await.unwrap();
    assert_eq!(
        recorded.stored(Section::LitellmSettings),
        Some(entries(r#"{"cost_margin_config": {"openai": 0.5}}"#))
    );
    assert_eq!(snapshot.baseline, Some(new_values));
    assert_eq!(recording(&recorded_events), ["save"]);
}

#[tokio::test]
async fn live_effects_save_config_keeps_config_unlocked_during_database_io() {
    let (setup, _, reached, release) = gated_setup(false);
    let old_section = entries(r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.1}}}"#);
    setup.config.lock().await.snapshot = old_section.clone();
    let saving = setup.cost();
    let probe = setup.cost();
    let new_values = entries(r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.5}}}"#);
    let mut snapshot = ConfigSnapshot {
        values: new_values.clone(),
        baseline: Some(old_section),
    };
    let mut save = saving.save_config(&mut snapshot);
    assert!(save.as_mut().now_or_never().is_none());
    timeout(Duration::from_secs(5), reached.notified())
        .await
        .expect("the database save starts");
    let live_flag = timeout(Duration::from_secs(5), probe.store_model_in_db())
        .await
        .expect("the live flag reads while the database save is suspended");
    assert!(live_flag);
    release.notify_one();
    save.await.unwrap();
    assert_eq!(snapshot.baseline, Some(new_values));
    let state = setup.config.lock().await;
    assert_eq!(
        state.snapshot.get("litellm_settings"),
        Some(&parse_json(r#"{"cost_margin_config": {"openai": 0.5}}"#))
    );
    assert_eq!(
        state.litellm_settings.get("cost_margin_config"),
        Some(&parse_json(r#"{"openai": 0.5}"#))
    );
}

#[tokio::test]
async fn live_effects_capturing_database_forwards_and_records_persisted_rows() {
    let probe = ProbeDatabase::default();
    let capture = CapturingDatabase {
        inner: &probe,
        persisted: SyncMutex::new(Vec::new()),
    };
    let values = entries(r#"{"KEY": "value"}"#);
    assert_eq!(capture.seal_environment(&values).unwrap(), values);
    let changed = entries(r#"{"cost_margin_config": {"openai": 0.5}}"#);
    let write = SectionWrite {
        section: Section::LitellmSettings,
        changed: changed.clone(),
        removed: BTreeSet::from(["gone".to_owned()]),
    };
    assert_eq!(
        capture.merge_section(&write).await.unwrap(),
        Some(changed.clone())
    );
    assert_eq!(
        capture.take_persisted(),
        vec![(Section::LitellmSettings, changed)]
    );
    assert!(capture.take_persisted().is_empty());
    let rows = vec![("top".to_owned(), JsonValue::Bool(true))];
    capture.insert_config(&rows).await.unwrap();
    assert_eq!(*probe.inserted.lock().unwrap(), rows);
    let deleted = BTreeSet::from(["OLD".to_owned()]);
    capture
        .merge_environment_variables(&values, &deleted)
        .await
        .unwrap();
    assert_eq!(*probe.environment.lock().unwrap(), vec![(values, deleted)]);
}

async fn apply_concurrent_updates(setup: &Setup) {
    let mut state = setup.config.lock().await;
    state.store_model_in_db = false;
    state
        .snapshot
        .insert("concurrent".to_owned(), JsonValue::Bool(true));
    state
        .general_settings
        .insert("concurrent_general", JsonValue::Bool(true))
        .unwrap();
    state.apply_section_row(
        Section::LitellmSettings,
        DbRow::LitellmSettings,
        entries(r#"{"mcp_tool_search":{"enabled":true}}"#),
    );
    state
        .litellm_settings
        .insert("concurrent_setting", JsonValue::Bool(true))
        .unwrap();
}

fn assert_saved_state(state: &ProxyConfigState) {
    assert!(!state.store_model_in_db_enabled());
    assert_eq!(
        state.snapshot.get("concurrent"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        state.snapshot.get("litellm_settings"),
        Some(&parse_json(r#"{"cost_margin_config": {"openai": 0.5}}"#))
    );
    assert_eq!(
        state.general_settings.get("concurrent_general"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        state.litellm_settings.get("concurrent_setting"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        state.litellm_settings.get("mcp_tool_search"),
        Some(&parse_json(r#"{"enabled":true}"#))
    );
    assert_eq!(
        state.litellm_settings.get("cost_margin_config"),
        Some(&parse_json(r#"{"openai": 0.5}"#))
    );
}

#[tokio::test]
async fn live_effects_save_config_keeps_concurrent_state_updates() {
    let (setup, _, reached, release) = gated_setup(false);
    let saving = setup.cost();
    let old_section = entries(r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.1}}}"#);
    let new_values = entries(r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.5}}}"#);
    let mut snapshot = ConfigSnapshot {
        values: new_values,
        baseline: Some(old_section),
    };
    let mut save = saving.save_config(&mut snapshot);
    assert!(save.as_mut().now_or_never().is_none());
    timeout(Duration::from_secs(5), reached.notified())
        .await
        .expect("the database save starts");
    apply_concurrent_updates(&setup).await;
    assert!(!setup.cost().store_model_in_db().await);
    release.notify_one();
    save.await.unwrap();
    let state = setup.config.lock().await;
    assert_saved_state(&state);
}

async fn seed_litellm(
    setup: &Setup,
    recorded: &RecordingDatabase,
    values: BTreeMap<String, JsonValue>,
) {
    let write = SectionWrite {
        section: Section::LitellmSettings,
        changed: values,
        removed: BTreeSet::new(),
    };
    let stored = recorded.merge_section(&write).await.unwrap();
    assert_eq!(stored.as_ref(), Some(&write.changed));
    setup.config.lock().await.apply_section_row(
        Section::LitellmSettings,
        DbRow::LitellmSettings,
        write.changed,
    );
}

struct OverlapScenario {
    setup: Setup,
    recorded: Arc<RecordingDatabase>,
    reached: Arc<Notify>,
    release: Arc<Notify>,
    margin: ConfigSnapshot,
    switch: ConfigSnapshot,
}

async fn overlap_scenario(after_commit: bool) -> OverlapScenario {
    let (setup, recorded, reached, release) = gated_setup(after_commit);
    let starting = entries(
        r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.1}, "block_requests_for_models_without_pricing": false, "unrelated_setting": true}}"#,
    );
    let stored = entries(
        r#"{"cost_margin_config": {"openai": 0.1}, "block_requests_for_models_without_pricing": false, "unrelated_setting": true}"#,
    );
    seed_litellm(&setup, recorded.as_ref(), stored).await;
    setup.config.lock().await.snapshot = starting.clone();
    let margin = ConfigSnapshot {
        values: entries(
            r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.5}, "block_requests_for_models_without_pricing": false, "unrelated_setting": true}}"#,
        ),
        baseline: Some(starting.clone()),
    };
    let switch = ConfigSnapshot {
        values: entries(
            r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.1}, "block_requests_for_models_without_pricing": true, "unrelated_setting": true}}"#,
        ),
        baseline: Some(starting),
    };
    OverlapScenario {
        setup,
        recorded,
        reached,
        release,
        margin,
        switch,
    }
}

async fn run_overlapping_saves(scenario: &mut OverlapScenario) {
    let saving = scenario.setup.cost();
    let mut save = saving.save_config(&mut scenario.margin);
    assert!(save.as_mut().now_or_never().is_none());
    timeout(Duration::from_secs(5), scenario.reached.notified())
        .await
        .expect("the database save reaches the gate");
    let other = scenario.setup.cost();
    let mut switch_save = other.save_config(&mut scenario.switch);
    assert!(switch_save.as_mut().now_or_never().is_none());
    scenario.release.notify_one();
    save.await.unwrap();
    switch_save.await.unwrap();
}

fn assert_merged_cost_state(state: &ProxyConfigState) {
    let raw = r#"{"cost_margin_config": {"openai": 0.5}, "block_requests_for_models_without_pricing": true, "unrelated_setting": true}"#;
    assert_eq!(
        state.snapshot.get("litellm_settings"),
        Some(&parse_json(raw))
    );
    assert_eq!(state.litellm_settings.resolved(), entries(raw));
}

#[tokio::test]
async fn live_effects_save_config_reconciles_persisted_row_after_commit() {
    let mut scenario = overlap_scenario(true).await;
    run_overlapping_saves(&mut scenario).await;
    let state = scenario.setup.config.lock().await;
    assert_merged_cost_state(&state);
}

#[tokio::test]
async fn live_effects_save_config_merges_overlapping_section_saves() {
    let mut scenario = overlap_scenario(false).await;
    run_overlapping_saves(&mut scenario).await;
    let state = scenario.setup.config.lock().await;
    assert_merged_cost_state(&state);
}

#[rstest]
#[case::before_commit(false)]
#[case::after_commit(true)]
#[tokio::test]
async fn live_effects_save_config_keeps_the_last_committed_margin_save(#[case] after_commit: bool) {
    let mut scenario = overlap_scenario(after_commit).await;
    scenario.switch.values = entries(
        r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.9}, "block_requests_for_models_without_pricing": false, "unrelated_setting": true}}"#,
    );
    run_overlapping_saves(&mut scenario).await;
    let raw = r#"{"cost_margin_config": {"openai": 0.9}, "block_requests_for_models_without_pricing": false, "unrelated_setting": true}"#;
    assert_eq!(
        scenario.recorded.stored(Section::LitellmSettings),
        Some(entries(raw))
    );
    let state = scenario.setup.config.lock().await;
    assert_eq!(
        state.snapshot.get("litellm_settings"),
        Some(&parse_json(raw))
    );
    assert_eq!(state.litellm_settings.resolved(), entries(raw));
}

#[tokio::test]
async fn live_effects_save_config_merges_overlapping_saves_without_a_baseline_section() {
    let (setup, recorded, reached, release) = gated_setup(true);
    let baseline = BTreeMap::new();
    let mut margin = ConfigSnapshot {
        values: entries(r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.5}}}"#),
        baseline: Some(baseline.clone()),
    };
    let mut switch = ConfigSnapshot {
        values: entries(
            r#"{"litellm_settings": {"block_requests_for_models_without_pricing": true}}"#,
        ),
        baseline: Some(baseline),
    };
    let live = setup.cost();
    let mut margin_save = live.save_config(&mut margin);
    assert!(margin_save.as_mut().now_or_never().is_none());
    timeout(Duration::from_secs(5), reached.notified())
        .await
        .expect("the margin database save reaches the gate");
    let mut switch_save = live.save_config(&mut switch);
    assert!(switch_save.as_mut().now_or_never().is_none());
    release.notify_one();
    margin_save.await.unwrap();
    switch_save.await.unwrap();
    let raw = r#"{"cost_margin_config": {"openai": 0.5}, "block_requests_for_models_without_pricing": true}"#;
    assert_eq!(
        recorded.stored(Section::LitellmSettings),
        Some(entries(raw))
    );
    let state = setup.config.lock().await;
    assert_eq!(
        state.snapshot.get("litellm_settings"),
        Some(&parse_json(raw))
    );
    assert_eq!(state.litellm_settings.resolved(), entries(raw));
}

fn set_litellm_setting(snapshot: &mut ConfigSnapshot, key: &str, value: JsonValue) {
    let Some(JsonValue::Object(settings)) = snapshot.values.get_mut("litellm_settings") else {
        panic!("a snapshot carries litellm_settings");
    };
    settings.insert(key.to_owned(), value);
}

#[tokio::test]
async fn live_effects_save_config_preserves_switch_saved_after_reload() {
    let recorded_events = events();
    let recorded = Arc::new(RecordingDatabase::new(&recorded_events));
    let database: Arc<dyn ConfigStateDatabase> = Arc::<RecordingDatabase>::clone(&recorded);
    let mut setup = Setup::new();
    setup.database = Some(database);
    let starting = entries(
        r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.1}, "block_requests_for_models_without_pricing": false, "unrelated_setting": true}}"#,
    );
    let stored = entries(
        r#"{"cost_margin_config": {"openai": 0.1}, "block_requests_for_models_without_pricing": false, "unrelated_setting": true}"#,
    );
    setup.overlay = fixture_with(starting.clone(), None);
    seed_litellm(&setup, recorded.as_ref(), stored).await;
    setup.config.lock().await.snapshot = starting;
    let live = setup.cost();
    let mut margin = live.reload_config().await.unwrap();
    let mut switch = live.reload_config().await.unwrap();
    set_litellm_setting(&mut switch, SWITCH_KEY, JsonValue::Bool(true));
    live.save_config(&mut switch).await.unwrap();
    set_litellm_setting(&mut margin, MARGIN_KEY, parse_json(r#"{"openai": 0.5}"#));
    live.save_config(&mut margin).await.unwrap();
    let raw = r#"{"cost_margin_config": {"openai": 0.5}, "block_requests_for_models_without_pricing": true, "unrelated_setting": true}"#;
    assert_eq!(
        recorded.stored(Section::LitellmSettings),
        Some(entries(raw))
    );
    let state = setup.config.lock().await;
    assert_eq!(
        state.snapshot.get("litellm_settings"),
        Some(&parse_json(raw))
    );
    assert_eq!(state.litellm_settings.resolved(), entries(raw));
}

#[tokio::test]
async fn live_effects_save_config_uses_staged_snapshot_without_baseline() {
    let (setup, recorded, reached, release) = gated_setup(false);
    let starting = entries(
        r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.1}, "block_requests_for_models_without_pricing": false, "unrelated_setting": true}}"#,
    );
    let stored = entries(
        r#"{"cost_margin_config": {"openai": 0.1}, "block_requests_for_models_without_pricing": false, "unrelated_setting": true}"#,
    );
    seed_litellm(&setup, recorded.as_ref(), stored).await;
    setup.config.lock().await.snapshot = starting;
    let mut snapshot = ConfigSnapshot {
        values: entries(
            r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.5}, "block_requests_for_models_without_pricing": false, "unrelated_setting": true}}"#,
        ),
        baseline: None,
    };
    let saving = setup.cost();
    let mut save = saving.save_config(&mut snapshot);
    assert!(save.as_mut().now_or_never().is_none());
    timeout(Duration::from_secs(5), reached.notified())
        .await
        .expect("the database save reaches the gate");
    let mut live_state = setup.config.lock().await;
    let Some(JsonValue::Object(settings)) = live_state.snapshot.get_mut("litellm_settings") else {
        panic!("the live snapshot carries litellm_settings");
    };
    settings.insert(SWITCH_KEY.to_owned(), JsonValue::Bool(true));
    drop(live_state);
    release.notify_one();
    save.await.unwrap();
    let state = setup.config.lock().await;
    let raw = r#"{"cost_margin_config": {"openai": 0.5}, "block_requests_for_models_without_pricing": true, "unrelated_setting": true}"#;
    assert_eq!(
        state.snapshot.get("litellm_settings"),
        Some(&parse_json(raw))
    );
}

#[tokio::test]
async fn live_effects_save_config_reconciles_section_key_removal() {
    let recorded_events = events();
    let recorded = Arc::new(RecordingDatabase::new(&recorded_events));
    let database: Arc<dyn ConfigStateDatabase> = Arc::<RecordingDatabase>::clone(&recorded);
    let mut setup = Setup::new();
    setup.database = Some(database);
    let starting = entries(
        r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.1}, "obsolete_setting": true}}"#,
    );
    let stored = entries(r#"{"cost_margin_config": {"openai": 0.1}, "obsolete_setting": true}"#);
    seed_litellm(&setup, recorded.as_ref(), stored).await;
    setup.config.lock().await.snapshot = starting.clone();
    let values = entries(
        r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.5}}, "new_top_key": true}"#,
    );
    let mut snapshot = ConfigSnapshot {
        values,
        baseline: Some(starting),
    };
    setup.cost().save_config(&mut snapshot).await.unwrap();
    assert_eq!(
        recorded.stored(Section::LitellmSettings),
        Some(entries(r#"{"cost_margin_config": {"openai": 0.5}}"#))
    );
    let state = setup.config.lock().await;
    assert_eq!(state.litellm_settings.get("obsolete_setting"), None);
    assert_eq!(
        state.litellm_settings.get("cost_margin_config"),
        Some(&parse_json(r#"{"openai": 0.5}"#))
    );
    assert_eq!(
        state.snapshot.get("litellm_settings"),
        Some(&parse_json(r#"{"cost_margin_config": {"openai": 0.5}}"#))
    );
    assert_eq!(
        state.snapshot.get("new_top_key"),
        Some(&JsonValue::Bool(true))
    );
}

#[tokio::test]
async fn live_effects_save_config_maps_failure_to_save() {
    let recorded_events = events();
    let database: Arc<dyn ConfigStateDatabase> = Arc::new(RecordingDatabase::failing(
        &recorded_events,
        DbError::NoDbConnected,
    ));
    let mut setup = Setup::new();
    setup.database = Some(database);
    let live = setup.cost();
    let old_section = entries(r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.1}}}"#);
    let new_values = entries(r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.5}}}"#);
    let mut snapshot = ConfigSnapshot {
        values: new_values,
        baseline: Some(old_section),
    };
    let before = snapshot.clone();
    let error = live.save_config(&mut snapshot).await.unwrap_err();
    assert_eq!(error, ConfigOverlayPortError::Save);
    assert_eq!(snapshot, before);
}

#[tokio::test]
async fn live_effects_reload_config_reads_shared_overlay() {
    let config = entries(r#"{"litellm_settings": {"cost_margin_config": {"openai": 0.1}}}"#);
    let mut setup = Setup::new();
    setup.overlay = fixture_with(config.clone(), None);
    let snapshot = setup.cost().reload_config().await.unwrap();
    assert_eq!(snapshot.values, config);
    assert_eq!(snapshot.baseline, Some(config));
}

#[rstest]
#[case::database(
    OverlayFailure::DatabaseUnavailable,
    ConfigOverlayPortError::DatabaseUnavailable
)]
#[case::reload(OverlayFailure::Reload, ConfigOverlayPortError::Reload)]
#[case::pass_through(OverlayFailure::PassThrough, ConfigOverlayPortError::Reload)]
#[tokio::test]
async fn live_effects_reload_config_maps_shared_failures(
    #[case] shared: OverlayFailure,
    #[case] expected: ConfigOverlayPortError,
) {
    let mut setup = Setup::new();
    setup.overlay = fixture_with(BTreeMap::new(), Some(shared));
    let error = setup.cost().reload_config().await.unwrap_err();
    assert_eq!(error, expected);
}

#[test]
fn live_effects_publisher_stores_override_keys() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let publisher = LiveSettingPublisher {
        overrides: Arc::clone(&overrides),
    };
    let team = parse_json(r#"{"max_budget": 10}"#);
    let search = parse_json("true");
    let user = parse_json(r#"{"max_tokens": 5}"#);
    publisher.publish(SettingKey::DefaultTeamParams, &team);
    publisher.publish(SettingKey::McpToolSearch, &search);
    publisher.publish(SettingKey::DefaultInternalUserParams, &user);
    assert_eq!(overrides.get("default_team_params"), Some(team));
    assert_eq!(overrides.get("mcp_tool_search"), Some(search));
    assert_eq!(overrides.get("default_internal_user_params"), Some(user));
}

#[test]
fn live_effects_publisher_leaves_reload_only_settings_alone() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let publisher = LiveSettingPublisher {
        overrides: Arc::clone(&overrides),
    };
    let value = parse_json(r#"{"enabled": true}"#);
    publisher.publish(SettingKey::McpSemanticToolFilter, &value);
    publisher.publish(SettingKey::WebsearchInterceptionParams, &value);
    assert_eq!(overrides.get("mcp_semantic_tool_filter"), None);
    assert_eq!(overrides.get("websearch_interception_params"), None);
}

fn cost_router(setup: &Setup) -> Router {
    let mut state = settings(&setup.overlay);
    state.cost = Arc::new(setup.cost());
    routes(state, Arc::<Fixture>::clone(&setup.overlay)).keyed
}

#[tokio::test]
async fn live_effects_cost_margin_patch_saves_and_publishes() {
    let recorded_events = events();
    let recorded = Arc::new(RecordingDatabase::new(&recorded_events));
    let database: Arc<dyn ConfigStateDatabase> = Arc::<RecordingDatabase>::clone(&recorded);
    let mut setup = Setup::new();
    setup.database = Some(database);
    let router = cost_router(&setup);
    let request = route_request("PATCH", MARGIN_PATH, Body::from(r#"{"openai": 0.5}"#));
    let (status, body) = send_request(&router, request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        parse_json(
            r#"{"message":"Cost margin configuration updated successfully","status":"success","values":{"openai":0.5}}"#
        )
    );
    let stored = parse_json(r#"{"openai": 0.5}"#);
    assert_eq!(setup.overrides.get(MARGIN_KEY), Some(stored.clone()));
    assert_eq!(
        recorded.stored(Section::LitellmSettings),
        Some(BTreeMap::from([(MARGIN_KEY.to_owned(), stored)]))
    );
    assert_eq!(recording(&recorded_events), ["save"]);
}

#[tokio::test]
async fn live_effects_switch_patch_publishes_only_after_a_successful_save() {
    let recorded_events = events();
    let recorded = Arc::new(RecordingDatabase::failing(
        &recorded_events,
        DbError::NoDbConnected,
    ));
    let mut setup = Setup::new();
    setup.database = Some(Arc::<RecordingDatabase>::clone(&recorded));
    let router = cost_router(&setup);
    let enable = || route_request("PATCH", SWITCH_PATH, Body::from(r#"{"enabled":true}"#));
    let (failed, _) = send_request(&router, enable()).await;
    assert_eq!(failed, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(recorded.stored(Section::LitellmSettings), None);
    assert_eq!(setup.overrides.get(SWITCH_KEY), None);
    let (status, body) = send_request(&router, enable()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, parse_json(r#"{"enabled":true}"#));
    assert_eq!(
        recorded.stored(Section::LitellmSettings),
        Some(BTreeMap::from([(
            SWITCH_KEY.to_owned(),
            JsonValue::Bool(true)
        )]))
    );
    assert_eq!(setup.overrides.get(SWITCH_KEY), Some(JsonValue::Bool(true)));
}

#[tokio::test]
async fn live_effects_unpriced_switch_get_reads_runtime_overrides() {
    let setup = Setup::new();
    let router = cost_router(&setup);
    let request = route_request("GET", SWITCH_PATH, Body::empty());
    let (status, body) = send_request(&router, request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, parse_json(r#"{"enabled": false}"#));
    setup.overrides.set(SWITCH_KEY, JsonValue::Bool(true));
    let next_request = route_request("GET", SWITCH_PATH, Body::empty());
    let (next_status, next_body) = send_request(&router, next_request).await;
    assert_eq!(next_status, StatusCode::OK);
    assert_eq!(next_body, parse_json(r#"{"enabled": true}"#));
}

#[test]
fn live_effects_apply_snapshot_value_replays_changed_value() {
    let mut current = entries(r#"{"litellm_settings":{"cost_margin_config":{"openai":0.2}}}"#);
    let before = entries(r#"{"litellm_settings":{"cost_margin_config":{"openai":0.1}}}"#);
    let saved = entries(r#"{"litellm_settings":{"cost_margin_config":{"openai":0.5}}}"#);
    apply_saved_snapshot(&mut current, &before, saved.clone());
    assert_eq!(current, saved);
}

#[test]
fn live_effects_snapshot_replays_replacements_and_removals() {
    let mut current = entries(r#"{"changed":{"old":1},"removed":true,"untouched":2}"#);
    let before = entries(r#"{"changed":false,"removed":true,"untouched":1}"#);
    let saved = entries(r#"{"changed":{"new":3},"untouched":1,"added":false}"#);
    apply_saved_snapshot(&mut current, &before, saved);
    assert_eq!(
        current,
        entries(r#"{"changed":{"new":3},"untouched":2,"added":false}"#)
    );
}
