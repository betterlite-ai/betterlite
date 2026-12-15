#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_env::EnvError;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackConfig, AuditCallbackDispatcher, AuditCallbackError, AuditCallbackFuture,
    AuditCallbackRegistry, AuditLogCallback, AuditTaskSpawner,
};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::AuditSettings;
use betterlite_server_base::audit_events::sink::{
    AuditEventSink, AuditLogRepository, AuditRepositoryError, SystemAuditClock,
};
use betterlite_server_mcp::proxy_config_state::database::{ConfigStateDatabase, SectionWrite};
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use rstest::rstest;
use serde_json::json;

use super::{LiveFieldRuntime, resolve_startup_settings};
use crate::config_fields::litellm_fields::{UI_FIELDS, UiLitellmField};
use crate::config_fields::ports::{
    ConfigFieldCaller, ConfigFieldDatabase, ConfigFieldRowError, ConfigFieldRows,
    ConfigFieldRuntime as _, ConfigFieldServices,
};
use crate::config_fields::read::list_config_general_settings;
use crate::config_fields::records::{
    ConfigFieldDelete, ConfigFieldUpdate, ConfigFieldUpdateResponse, ConfigList, ConfigType,
};
use crate::config_fields::write::{delete_config_general_settings, update_config_general_settings};
use crate::config_overlay_port::runtime_overrides::RuntimeOverrides;
use crate::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use crate::plugin_routes::config::PluginRegistry;

fn ui_field(name: &str) -> UiLitellmField {
    UI_FIELDS
        .into_iter()
        .find(|field| field.name == name)
        .expect("a UI field")
}

fn admin_caller() -> ConfigFieldCaller {
    ConfigFieldCaller {
        user_id: Some("admin-user".to_owned()),
        user_role: Some("proxy_admin".to_owned()),
        api_key: None,
    }
}

fn assert_ui_response(written: ConfigFieldUpdateResponse, message: &str) {
    match written {
        ConfigFieldUpdateResponse::Ui(body) => {
            assert_eq!(body.message, message);
            assert_eq!(body.status, "success");
        }
        ConfigFieldUpdateResponse::Row(row) => panic!("a UI answer, got {row:?}"),
    }
}

fn valid_ui_value(name: &str) -> JsonValue {
    match name {
        "budget_exceeded_throttle_percentage" => json!(0.5_f64),
        "enable_anthropic_prompt_caching" | "openai_system_messages_first" | "budget_rollover" => {
            json!(true)
        }
        "anthropic_prompt_caching_ttl" => json!("1h"),
        "max_ui_session_budget" => json!(2.5_f64),
        _ => panic!("unknown UI field {name}"),
    }
}

struct NoCallbacks;

impl AuditCallbackRegistry for NoCallbacks {
    fn resolve(&self, _name: &str) -> Option<Arc<dyn AuditLogCallback>> {
        None
    }

    fn build_dedicated_s3_logger(
        &self,
        _params: &JsonValue,
    ) -> Result<Arc<dyn AuditLogCallback>, AuditCallbackError> {
        Err(AuditCallbackError::Failed)
    }
}

struct DroppingSpawner;

impl AuditTaskSpawner for DroppingSpawner {
    fn spawn(&self, task: AuditCallbackFuture) {
        drop(task);
    }
}

struct DisabledAuditSettings;

impl AuditSettings for DisabledAuditSettings {
    fn is_audit_logging_enabled(&self, _explicit: Option<bool>) -> bool {
        false
    }

    fn audit_log_callbacks(&self) -> &[AuditCallbackConfig] {
        &[]
    }

    fn s3_audit_callback_params(&self) -> Option<&JsonValue> {
        None
    }
}

struct NoAuditRows;

#[async_trait]
impl AuditLogRepository for NoAuditRows {
    fn available(&self) -> bool {
        false
    }

    async fn insert_audit_log(&self, _record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        Ok(())
    }
}

fn audit_sink() -> AuditEventSink {
    let dispatcher = AuditCallbackDispatcher::new(Arc::new(NoCallbacks), Arc::new(DroppingSpawner));
    AuditEventSink {
        settings: Arc::new(DisabledAuditSettings),
        callbacks: Arc::new(dispatcher),
        repository: Arc::new(NoAuditRows),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| "audit-id".to_owned()),
    }
}

struct StoredRows {
    litellm_settings: Option<JsonValue>,
}

#[async_trait]
impl ConfigFieldRows for StoredRows {
    async fn config_param(&self, name: &str) -> Result<Option<JsonValue>, ConfigFieldRowError> {
        if name == "litellm_settings" {
            return Ok(self.litellm_settings.clone());
        }
        Ok(None)
    }
}

#[derive(Default)]
struct RecordingStore {
    writes: Mutex<Vec<SectionWrite>>,
}

impl RecordingStore {
    fn wrote(&self) -> Vec<SectionWrite> {
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ConfigStateDatabase for RecordingStore {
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
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(write.clone());
        Ok(None)
    }

    async fn insert_config(&self, _rows: &[(String, JsonValue)]) -> Result<(), ConfigStateError> {
        Ok(())
    }

    async fn merge_environment_variables(
        &self,
        _sealed: &BTreeMap<String, JsonValue>,
        _deleted: &BTreeSet<String>,
    ) -> Result<(), ConfigStateError> {
        Ok(())
    }
}

struct Overlay {
    config: ConfigWithBaseline,
}

#[async_trait]
impl ConfigOverlayPort for Overlay {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        Ok(self.config.clone())
    }

    async fn serve_pass_through_endpoints(
        &self,
        _db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        Ok(())
    }
}

struct TestEnv {
    overrides: Arc<RuntimeOverrides>,
    runtime: LiveFieldRuntime,
    state: ProxyConfigState,
    database: ConfigFieldDatabase,
    plugins: PluginRegistry,
    sink: AuditEventSink,
    overlay: Overlay,
    store: Arc<RecordingStore>,
}

fn prompt_caching_env(
    prompt_caching: Option<&str>,
    prompt_caching_ttl: Option<&str>,
) -> BTreeMap<String, String> {
    let mut environment = BTreeMap::new();
    if let Some(value) = prompt_caching {
        environment.insert(
            "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING".to_owned(),
            value.to_owned(),
        );
    }
    if let Some(value) = prompt_caching_ttl {
        environment.insert(
            "LITELLM_ANTHROPIC_PROMPT_CACHING_TTL".to_owned(),
            value.to_owned(),
        );
    }
    environment
}

fn test_env(loaded_settings: BTreeMap<String, JsonValue>) -> TestEnv {
    environment_test_env(loaded_settings, None, None)
}

fn environment_test_env(
    loaded_settings: BTreeMap<String, JsonValue>,
    prompt_caching: Option<&str>,
    prompt_caching_ttl: Option<&str>,
) -> TestEnv {
    let environment = prompt_caching_env(prompt_caching, prompt_caching_ttl);
    build_test_env(loaded_settings, &environment)
}

fn build_test_env(
    loaded_settings: BTreeMap<String, JsonValue>,
    environment: &BTreeMap<String, String>,
) -> TestEnv {
    let overrides = Arc::new(RuntimeOverrides::default());
    let store = Arc::new(RecordingStore::default());
    let store_port: Arc<dyn ConfigStateDatabase> = Arc::<RecordingStore>::clone(&store);
    let rows: Arc<dyn ConfigFieldRows> = Arc::new(StoredRows {
        litellm_settings: None,
    });
    let resolved =
        resolve_startup_settings(loaded_settings, environment).expect("startup settings");
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), resolved);
    TestEnv {
        runtime,
        overrides,
        state: ProxyConfigState::new(PathBuf::from("/nonexistent/config.yaml"), true),
        database: ConfigFieldDatabase {
            rows,
            store: store_port,
        },
        plugins: PluginRegistry::default(),
        sink: audit_sink(),
        overlay: Overlay {
            config: ConfigWithBaseline::from_values(BTreeMap::new()),
        },
        store,
    }
}

macro_rules! services {
    ($env:expr) => {
        ConfigFieldServices {
            state: &mut $env.state,
            database: Some(&$env.database),
            runtime: &$env.runtime,
            plugins: &$env.plugins,
            audit: &$env.sink,
            overlay: &$env.overlay,
        }
    };
}

fn listed_entry<'list>(listed: &'list [ConfigList], name: &str) -> &'list ConfigList {
    listed
        .iter()
        .find(|entry| entry.field_name == name)
        .expect("a listed field")
}

fn provider_destination(host: &str) -> AllowedDestination {
    AllowedDestination {
        host: host.to_owned(),
        scheme: None,
        port: None,
    }
}

#[test]
fn live_runtime_ui_field_reads_loaded_settings_then_defaults() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let loaded = BTreeMap::from([("budget_rollover".to_owned(), json!(true))]);
    let runtime = LiveFieldRuntime::new(overrides, loaded);
    assert_eq!(
        runtime.ui_litellm_field(ui_field("budget_rollover")),
        json!(true)
    );
    assert_eq!(
        runtime.ui_litellm_field(ui_field("max_ui_session_budget")),
        json!(1.0_f64)
    );
    assert_eq!(
        runtime.ui_litellm_field(ui_field("budget_exceeded_throttle_percentage")),
        JsonValue::Null
    );
}

#[test]
fn live_runtime_loaded_null_is_kept_over_defaults() {
    let loaded = BTreeMap::from([("max_ui_session_budget".to_owned(), JsonValue::Null)]);
    let runtime = LiveFieldRuntime::new(Arc::new(RuntimeOverrides::default()), loaded);
    assert_eq!(
        runtime.ui_litellm_field(ui_field("max_ui_session_budget")),
        JsonValue::Null
    );
}

#[test]
fn live_runtime_unlisted_ui_field_falls_back_to_its_default() {
    let mut field = ui_field("max_ui_session_budget");
    field.name = "unlisted_ui_field";
    let runtime = LiveFieldRuntime::new(Arc::new(RuntimeOverrides::default()), BTreeMap::new());
    assert_eq!(runtime.ui_litellm_field(field), json!(1.0_f64));
}

#[test]
fn live_runtime_ui_field_prefers_a_stored_value_over_loaded_settings() {
    let overrides = Arc::new(RuntimeOverrides::default());
    overrides.set("budget_rollover", JsonValue::Null);
    let loaded = BTreeMap::from([("budget_rollover".to_owned(), json!(true))]);
    let runtime = LiveFieldRuntime::new(overrides, loaded);
    assert_eq!(
        runtime.ui_litellm_field(ui_field("budget_rollover")),
        JsonValue::Null
    );
}

#[test]
fn live_runtime_set_ui_field_writes_the_override_store() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let loaded = BTreeMap::from([("max_ui_session_budget".to_owned(), json!(2.0_f64))]);
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), loaded);
    let field = ui_field("max_ui_session_budget");
    runtime.set_ui_litellm_field(field, json!(5.5_f64));
    assert_eq!(runtime.ui_litellm_field(field), json!(5.5_f64));
    assert_eq!(overrides.get(field.name), Some(json!(5.5_f64)));
}

#[test]
fn live_runtime_every_ui_field_is_stored_in_the_overrides() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let all_stored = UI_FIELDS.into_iter().all(|field| {
        let expected = valid_ui_value(field.name);
        runtime.set_ui_litellm_field(field, expected.clone());
        let stored_value = overrides.get(field.name);
        let live_value = runtime.ui_litellm_field(field);
        stored_value.as_ref() == Some(&expected) && live_value == expected
    });
    assert!(all_stored, "every UI field is stored and read back");
}

fn runtime_with_environment(
    loaded: BTreeMap<String, JsonValue>,
    prompt_caching: Option<&str>,
    prompt_caching_ttl: Option<&str>,
) -> LiveFieldRuntime {
    environment_test_env(loaded, prompt_caching, prompt_caching_ttl).runtime
}

#[test]
fn live_runtime_ui_fields_read_prompt_caching_env() {
    let runtime = runtime_with_environment(BTreeMap::new(), Some("true"), Some("1h"));
    assert_eq!(
        runtime.ui_litellm_field(ui_field("enable_anthropic_prompt_caching")),
        json!(true)
    );
    assert_eq!(
        runtime.ui_litellm_field(ui_field("anthropic_prompt_caching_ttl")),
        json!("1h")
    );
}

#[test]
fn live_runtime_prompt_caching_env_accepts_case_and_five_minutes() {
    let runtime = runtime_with_environment(BTreeMap::new(), Some("TRUE"), Some("5m"));
    assert_eq!(
        runtime.ui_litellm_field(ui_field("enable_anthropic_prompt_caching")),
        json!(true)
    );
    assert_eq!(
        runtime.ui_litellm_field(ui_field("anthropic_prompt_caching_ttl")),
        json!("5m")
    );
}

#[test]
fn live_runtime_prompt_caching_env_trims_shared_parser_values() {
    let runtime = runtime_with_environment(BTreeMap::new(), Some(" yes "), Some(" 1h "));
    assert_eq!(
        runtime.ui_litellm_field(ui_field("enable_anthropic_prompt_caching")),
        json!(true)
    );
    assert_eq!(
        runtime.ui_litellm_field(ui_field("anthropic_prompt_caching_ttl")),
        json!("1h")
    );
}

#[test]
fn live_runtime_prompt_caching_env_treats_empty_flag_and_unknown_ttl_as_unset() {
    let runtime = runtime_with_environment(BTreeMap::new(), Some("  "), Some("10m"));
    assert_eq!(
        runtime.ui_litellm_field(ui_field("enable_anthropic_prompt_caching")),
        json!(false)
    );
    assert_eq!(
        runtime.ui_litellm_field(ui_field("anthropic_prompt_caching_ttl")),
        JsonValue::Null
    );
}

#[test]
fn live_runtime_invalid_prompt_caching_env_is_an_error() {
    let environment = prompt_caching_env(Some("maybe"), None);
    let Err(error) = resolve_startup_settings(BTreeMap::new(), &environment) else {
        panic!("an invalid flag is an error");
    };
    assert_eq!(
        error,
        EnvError::Bool {
            name: "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING".to_owned(),
        }
    );
    assert!(
        error
            .to_string()
            .contains("LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING")
    );
}

#[test]
fn live_runtime_file_settings_replace_prompt_caching_env() {
    let loaded = BTreeMap::from([
        ("enable_anthropic_prompt_caching".to_owned(), json!(false)),
        ("anthropic_prompt_caching_ttl".to_owned(), json!("5m")),
    ]);
    let runtime = runtime_with_environment(loaded, Some("true"), Some("1h"));
    assert_eq!(
        runtime.ui_litellm_field(ui_field("enable_anthropic_prompt_caching")),
        json!(false)
    );
    assert_eq!(
        runtime.ui_litellm_field(ui_field("anthropic_prompt_caching_ttl")),
        json!("5m")
    );
}

#[test]
fn live_runtime_loaded_null_replaces_prompt_caching_env() {
    let loaded = BTreeMap::from([("anthropic_prompt_caching_ttl".to_owned(), JsonValue::Null)]);
    let runtime = runtime_with_environment(loaded, Some("true"), Some("1h"));
    assert_eq!(
        runtime.ui_litellm_field(ui_field("enable_anthropic_prompt_caching")),
        json!(true)
    );
    assert_eq!(
        runtime.ui_litellm_field(ui_field("anthropic_prompt_caching_ttl")),
        JsonValue::Null
    );
}

#[test]
fn live_runtime_override_replaces_prompt_caching_env() {
    let overrides = Arc::new(RuntimeOverrides::default());
    overrides.set("enable_anthropic_prompt_caching", json!(false));
    overrides.set("anthropic_prompt_caching_ttl", json!("5m"));
    let environment = prompt_caching_env(Some("true"), Some("1h"));
    let resolved =
        resolve_startup_settings(BTreeMap::new(), &environment).expect("startup settings");
    let runtime = LiveFieldRuntime::new(overrides, resolved);
    assert_eq!(
        runtime.ui_litellm_field(ui_field("enable_anthropic_prompt_caching")),
        json!(false)
    );
    assert_eq!(
        runtime.ui_litellm_field(ui_field("anthropic_prompt_caching_ttl")),
        json!("5m")
    );
}

#[test]
fn live_runtime_ssrf_validation_only_changes_validation() {
    let overrides = Arc::new(RuntimeOverrides::default());
    overrides
        .set_user_url_allowed_hosts(json!(["user.example"]))
        .unwrap();
    overrides
        .set_provider_url_allowed_hosts(json!(["provider.example"]))
        .unwrap();
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let general = BTreeMap::from([("user_url_validation".to_owned(), json!(false))]);
    runtime.apply_ssrf_settings(&general);
    assert_eq!(overrides.user_url_validation(), Some(false));
    assert_eq!(
        overrides.user_url_allowed_hosts(),
        Some(vec!["user.example".to_owned()])
    );
    assert_eq!(
        overrides.provider_url_allowed_hosts(),
        Some(vec![provider_destination("provider.example")])
    );
}

#[test]
fn live_runtime_ssrf_without_keys_keeps_the_policy() {
    let overrides = Arc::new(RuntimeOverrides::default());
    overrides
        .set_user_url_allowed_hosts(json!(["user.example"]))
        .unwrap();
    overrides.set_user_url_validation(false);
    overrides
        .set_provider_url_allowed_hosts(json!(["provider.example"]))
        .unwrap();
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let general = BTreeMap::from([("max_parallel_requests".to_owned(), json!(10_i32))]);
    runtime.apply_ssrf_settings(&general);
    assert_eq!(overrides.user_url_validation(), Some(false));
    assert_eq!(
        overrides.user_url_allowed_hosts(),
        Some(vec!["user.example".to_owned()])
    );
    assert_eq!(
        overrides.provider_url_allowed_hosts(),
        Some(vec![provider_destination("provider.example")])
    );
}

#[test]
fn live_runtime_ssrf_replaces_all_three_policy_fields() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let general = BTreeMap::from([
        (
            "user_url_allowed_hosts".to_owned(),
            json!(["api.example", "b.example:8443"]),
        ),
        ("user_url_validation".to_owned(), json!(" FaLsE ")),
        (
            "provider_url_destination_allowed_hosts".to_owned(),
            json!(["provider.example"]),
        ),
    ]);
    runtime.apply_ssrf_settings(&general);
    assert_eq!(overrides.user_url_validation(), Some(false));
    assert_eq!(
        overrides.user_url_allowed_hosts(),
        Some(vec!["api.example".to_owned(), "b.example:8443".to_owned()])
    );
    assert_eq!(
        overrides.provider_url_allowed_hosts(),
        Some(vec![provider_destination("provider.example")])
    );
}

#[test]
fn live_runtime_ssrf_user_hosts_keeps_other_policies() {
    let overrides = Arc::new(RuntimeOverrides::default());
    overrides.set_user_url_validation(false);
    overrides
        .set_provider_url_allowed_hosts(json!(["provider.example"]))
        .unwrap();
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let general = BTreeMap::from([("user_url_allowed_hosts".to_owned(), json!(["user.example"]))]);
    runtime.apply_ssrf_settings(&general);
    assert_eq!(
        overrides.user_url_allowed_hosts(),
        Some(vec!["user.example".to_owned()])
    );
    assert_eq!(overrides.user_url_validation(), Some(false));
    assert_eq!(
        overrides.provider_url_allowed_hosts(),
        Some(vec![provider_destination("provider.example")])
    );
}

#[test]
fn live_runtime_ssrf_provider_hosts_keeps_other_policies() {
    let overrides = Arc::new(RuntimeOverrides::default());
    overrides
        .set_user_url_allowed_hosts(json!(["user.example"]))
        .unwrap();
    overrides.set_user_url_validation(false);
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let general = BTreeMap::from([(
        "provider_url_destination_allowed_hosts".to_owned(),
        json!(["new-provider.example"]),
    )]);
    runtime.apply_ssrf_settings(&general);
    assert_eq!(
        overrides.provider_url_allowed_hosts(),
        Some(vec![provider_destination("new-provider.example")])
    );
    assert_eq!(
        overrides.user_url_allowed_hosts(),
        Some(vec!["user.example".to_owned()])
    );
    assert_eq!(overrides.user_url_validation(), Some(false));
}

#[test]
fn live_runtime_ssrf_invalid_host_list_keeps_the_previous_policy() {
    let overrides = Arc::new(RuntimeOverrides::default());
    overrides
        .set_user_url_allowed_hosts(json!(["user.example"]))
        .unwrap();
    overrides
        .set_provider_url_allowed_hosts(json!(["provider.example"]))
        .unwrap();
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let general = BTreeMap::from([
        ("user_url_allowed_hosts".to_owned(), json!("not-a-list")),
        (
            "provider_url_destination_allowed_hosts".to_owned(),
            json!(4_i32),
        ),
    ]);
    runtime.apply_ssrf_settings(&general);
    assert_eq!(
        overrides.user_url_allowed_hosts(),
        Some(vec!["user.example".to_owned()])
    );
    assert_eq!(
        overrides.provider_url_allowed_hosts(),
        Some(vec![provider_destination("provider.example")])
    );
}

#[test]
fn live_runtime_ssrf_unrecognized_validation_keeps_the_policy() {
    let overrides = Arc::new(RuntimeOverrides::default());
    overrides.set_user_url_validation(false);
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let unknown = BTreeMap::from([("user_url_validation".to_owned(), json!("maybe"))]);
    runtime.apply_ssrf_settings(&unknown);
    assert_eq!(overrides.user_url_validation(), Some(false));
    let null = BTreeMap::from([("user_url_validation".to_owned(), json!(null))]);
    runtime.apply_ssrf_settings(&null);
    assert_eq!(overrides.user_url_validation(), Some(false));
}

#[test]
fn live_runtime_ssrf_unrecognized_validation_leaves_it_unset() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let unknown = BTreeMap::from([("user_url_validation".to_owned(), json!("maybe"))]);
    runtime.apply_ssrf_settings(&unknown);
    assert_eq!(overrides.user_url_validation(), None);
    let null = BTreeMap::from([("user_url_validation".to_owned(), json!(null))]);
    runtime.apply_ssrf_settings(&null);
    assert_eq!(overrides.user_url_validation(), None);
}

#[test]
fn live_runtime_ssrf_null_host_lists_clear_the_policy() {
    let overrides = Arc::new(RuntimeOverrides::default());
    overrides
        .set_user_url_allowed_hosts(json!(["user.example"]))
        .unwrap();
    overrides
        .set_provider_url_allowed_hosts(json!(["provider.example"]))
        .unwrap();
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let general = BTreeMap::from([
        ("user_url_allowed_hosts".to_owned(), json!(null)),
        (
            "provider_url_destination_allowed_hosts".to_owned(),
            json!(null),
        ),
    ]);
    runtime.apply_ssrf_settings(&general);
    assert_eq!(overrides.user_url_allowed_hosts(), Some(Vec::new()));
    assert_eq!(overrides.provider_url_allowed_hosts(), Some(Vec::new()));
}

#[test]
fn live_runtime_ssrf_validation_true_text_sets_true() {
    let overrides = Arc::new(RuntimeOverrides::default());
    overrides.set_user_url_validation(false);
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let general = BTreeMap::from([("user_url_validation".to_owned(), json!(" True "))]);
    runtime.apply_ssrf_settings(&general);
    assert_eq!(overrides.user_url_validation(), Some(true));
}

#[test]
fn live_runtime_ssrf_numeric_validation_uses_zero() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let nonzero = BTreeMap::from([("user_url_validation".to_owned(), json!(2.5_f64))]);
    runtime.apply_ssrf_settings(&nonzero);
    assert_eq!(overrides.user_url_validation(), Some(true));
    let zero = BTreeMap::from([("user_url_validation".to_owned(), json!(0_i32))]);
    runtime.apply_ssrf_settings(&zero);
    assert_eq!(overrides.user_url_validation(), Some(false));
}

#[test]
fn live_runtime_ssrf_list_validation_uses_emptiness() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let empty = BTreeMap::from([("user_url_validation".to_owned(), json!([]))]);
    runtime.apply_ssrf_settings(&empty);
    assert_eq!(overrides.user_url_validation(), Some(false));
    let filled = BTreeMap::from([("user_url_validation".to_owned(), json!([0_i32]))]);
    runtime.apply_ssrf_settings(&filled);
    assert_eq!(overrides.user_url_validation(), Some(true));
}

#[test]
fn live_runtime_ssrf_object_validation_uses_emptiness() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let runtime = LiveFieldRuntime::new(Arc::clone(&overrides), BTreeMap::new());
    let empty = BTreeMap::from([(
        "user_url_validation".to_owned(),
        JsonValue::Object(BTreeMap::<String, JsonValue>::new().into_iter().collect()),
    )]);
    runtime.apply_ssrf_settings(&empty);
    assert_eq!(overrides.user_url_validation(), Some(false));
    let filled = BTreeMap::from([(
        "user_url_validation".to_owned(),
        JsonValue::Object(
            BTreeMap::from([("a".to_owned(), json!(1_i32))])
                .into_iter()
                .collect(),
        ),
    )]);
    runtime.apply_ssrf_settings(&filled);
    assert_eq!(overrides.user_url_validation(), Some(true));
}

#[rstest]
#[case::true_string(json!("true"), Some(true))]
#[case::false_string(json!("false"), Some(false))]
#[case::padded_mixed_case(json!(" FaLsE "), Some(false))]
#[case::boolean_true(json!(true), Some(true))]
#[case::boolean_false(json!(false), Some(false))]
#[case::nonzero_integer(json!(3_i32), Some(true))]
#[case::zero_integer(json!(0_i32), Some(false))]
#[case::nonzero_float(json!(1.5_f64), Some(true))]
#[case::zero_float(json!(0.0_f64), Some(false))]
#[case::empty_list(json!([]), Some(false))]
#[case::nonempty_list(json!([0_i32]), Some(true))]
#[case::empty_object(JsonValue::Object(BTreeMap::<String, JsonValue>::new().into_iter().collect()), Some(false))]
#[case::nonempty_object(JsonValue::Object(BTreeMap::from([("a".to_owned(), json!(1_i32))]).into_iter().collect()), Some(true))]
#[case::unknown_string(json!("yes"), None)]
#[case::empty_string(json!(""), None)]
#[case::null(json!(null), None)]
fn live_runtime_normalize_user_url_validation(
    #[case] value: JsonValue,
    #[case] expected: Option<bool>,
) {
    assert_eq!(super::normalize_user_url_validation(&value), expected);
}

#[tokio::test]
async fn live_runtime_list_answers_the_runtime_ui_values() {
    let loaded = BTreeMap::from([("openai_system_messages_first".to_owned(), json!(true))]);
    let mut env = test_env(loaded);
    env.overrides
        .set("budget_exceeded_throttle_percentage", json!(0.5_f64));
    let listed = list_config_general_settings(services!(env), &admin_caller())
        .await
        .expect("the config list");
    let throttle = listed_entry(&listed, "budget_exceeded_throttle_percentage");
    assert_eq!(throttle.field_value, json!(0.5_f64));
    assert_eq!(throttle.stored_in_db, Some(false));
    let system_first = listed_entry(&listed, "openai_system_messages_first");
    assert_eq!(system_first.field_value, json!(true));
    assert_eq!(system_first.stored_in_db, Some(false));
}

#[tokio::test]
async fn live_runtime_list_reports_defaults_for_unset_fields() {
    let mut env = test_env(BTreeMap::new());
    let listed = list_config_general_settings(services!(env), &admin_caller())
        .await
        .expect("the config list");
    let budget = listed_entry(&listed, "max_ui_session_budget");
    assert_eq!(budget.field_value, json!(1.0_f64));
    assert_eq!(budget.stored_in_db, None);
    let prompt_caching = listed_entry(&listed, "enable_anthropic_prompt_caching");
    assert_eq!(prompt_caching.field_value, json!(false));
    assert_eq!(prompt_caching.stored_in_db, None);
    let system_first = listed_entry(&listed, "openai_system_messages_first");
    assert_eq!(system_first.field_value, json!(false));
    assert_eq!(system_first.stored_in_db, None);
    let rollover = listed_entry(&listed, "budget_rollover");
    assert_eq!(rollover.field_value, json!(false));
    assert_eq!(rollover.stored_in_db, None);
    let throttle = listed_entry(&listed, "budget_exceeded_throttle_percentage");
    assert_eq!(throttle.field_value, JsonValue::Null);
    assert_eq!(throttle.stored_in_db, None);
    let ttl = listed_entry(&listed, "anthropic_prompt_caching_ttl");
    assert_eq!(ttl.field_value, JsonValue::Null);
    assert_eq!(ttl.stored_in_db, None);
}

#[tokio::test]
async fn live_runtime_list_reports_prompt_caching_env_values() {
    let mut env = environment_test_env(BTreeMap::new(), Some("true"), Some("1h"));
    let listed = list_config_general_settings(services!(env), &admin_caller())
        .await
        .expect("the config list");
    let prompt_caching = listed_entry(&listed, "enable_anthropic_prompt_caching");
    assert_eq!(prompt_caching.field_value, json!(true));
    assert_eq!(prompt_caching.stored_in_db, Some(false));
    let ttl = listed_entry(&listed, "anthropic_prompt_caching_ttl");
    assert_eq!(ttl.field_value, json!("1h"));
    assert_eq!(ttl.stored_in_db, Some(false));
}

#[tokio::test]
async fn live_runtime_list_reports_false_prompt_caching_env_flag() {
    let mut env = environment_test_env(BTreeMap::new(), Some("false"), Some("1h"));
    let listed = list_config_general_settings(services!(env), &admin_caller())
        .await
        .expect("the config list");
    let prompt_caching = listed_entry(&listed, "enable_anthropic_prompt_caching");
    assert_eq!(prompt_caching.field_value, json!(false));
    assert_eq!(prompt_caching.stored_in_db, None);
    let ttl = listed_entry(&listed, "anthropic_prompt_caching_ttl");
    assert_eq!(ttl.field_value, json!("1h"));
    assert_eq!(ttl.stored_in_db, Some(false));
}

#[tokio::test]
async fn live_runtime_update_sets_the_ui_field_in_the_store() {
    let mut env = test_env(BTreeMap::new());
    let update = ConfigFieldUpdate {
        field_name: "budget_rollover".to_owned(),
        field_value: json!(true),
        config_type: ConfigType::GeneralSettings,
    };
    let written = update_config_general_settings(services!(env), &admin_caller(), &update)
        .await
        .expect("the UI update");
    match written {
        ConfigFieldUpdateResponse::Ui(body) => {
            assert_eq!(body.message, "Field budget_rollover updated");
            assert_eq!(body.status, "success");
        }
        ConfigFieldUpdateResponse::Row(row) => panic!("a UI answer, got {row:?}"),
    }
    assert_eq!(env.overrides.get("budget_rollover"), Some(json!(true)));
    assert_eq!(
        env.runtime.ui_litellm_field(ui_field("budget_rollover")),
        json!(true)
    );
    let writes = env.store.wrote();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].section, Section::LitellmSettings);
    assert_eq!(writes[0].changed.get("budget_rollover"), Some(&json!(true)));
}

#[tokio::test]
async fn live_runtime_reset_stores_the_default_in_the_override_store() {
    let loaded = BTreeMap::from([("max_ui_session_budget".to_owned(), json!(2.0_f64))]);
    let mut env = test_env(loaded);
    let delete = ConfigFieldDelete {
        field_name: "max_ui_session_budget".to_owned(),
        config_type: ConfigType::GeneralSettings,
    };
    delete_config_general_settings(services!(env), &admin_caller(), &delete)
        .await
        .expect("the UI reset");
    assert_eq!(
        env.overrides.get("max_ui_session_budget"),
        Some(json!(1.0_f64))
    );
    assert_eq!(
        env.runtime
            .ui_litellm_field(ui_field("max_ui_session_budget")),
        json!(1.0_f64)
    );
}

#[tokio::test]
async fn live_runtime_ttl_update_then_reset_stores_an_explicit_null() {
    let loaded = BTreeMap::from([("anthropic_prompt_caching_ttl".to_owned(), json!("5m"))]);
    let mut env = test_env(loaded);
    let update = ConfigFieldUpdate {
        field_name: "anthropic_prompt_caching_ttl".to_owned(),
        field_value: json!("1h"),
        config_type: ConfigType::GeneralSettings,
    };
    let written = update_config_general_settings(services!(env), &admin_caller(), &update)
        .await
        .expect("the TTL update");
    assert_ui_response(written, "Field anthropic_prompt_caching_ttl updated");
    assert_eq!(
        env.overrides.get("anthropic_prompt_caching_ttl"),
        Some(json!("1h"))
    );
    assert_eq!(
        env.runtime
            .ui_litellm_field(ui_field("anthropic_prompt_caching_ttl")),
        json!("1h")
    );
    let delete = ConfigFieldDelete {
        field_name: "anthropic_prompt_caching_ttl".to_owned(),
        config_type: ConfigType::GeneralSettings,
    };
    let reset_response = delete_config_general_settings(services!(env), &admin_caller(), &delete)
        .await
        .expect("the TTL reset");
    assert_ui_response(reset_response, "Field anthropic_prompt_caching_ttl reset");
    assert_eq!(
        env.overrides.get("anthropic_prompt_caching_ttl"),
        Some(JsonValue::Null)
    );
    assert_eq!(
        env.runtime
            .ui_litellm_field(ui_field("anthropic_prompt_caching_ttl")),
        JsonValue::Null
    );
}
