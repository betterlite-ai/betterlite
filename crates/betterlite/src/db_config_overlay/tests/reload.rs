use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;

use betterlite_config::sections::includes::{IncludeError, MAX_CONFIG_BYTES};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::bucket_config::error::BucketConfigError;
use rstest::rstest;
use tempfile::TempDir;

use super::support::{
    MockVault, RecordingRuntime, bucket_source, database, environment, file_source, json,
    reload_config, state, write_config,
};
use crate::config_boot::test_support::{capture_logs, secret_lookup};
use crate::db_config_overlay::environ::Resolver;
use crate::db_config_overlay::error::OverlayError;
use crate::db_config_overlay::source::{ConfigSource, parse_config_file};

const BUCKET_ENV: [(&str, &str); 2] = [
    ("LITELLM_CONFIG_BUCKET_NAME", "configs"),
    ("LITELLM_CONFIG_BUCKET_OBJECT_KEY", "proxy.yaml"),
];

async fn reload_file(
    yaml: &str,
    env: &mut BTreeMap<String, String>,
) -> Result<JsonValue, OverlayError> {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), yaml);
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let reloaded = reload_config(&mut overlay, &file_source(&path), None, env).await?;
    Ok(reloaded.values.into_iter().collect::<JsonValue>())
}

#[tokio::test]
async fn reload_returns_the_file_config_as_its_own_baseline() {
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "model_list:\n  - model_name: gpt\ngeneral_settings:\n  master_key: sk-file\n",
    );
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let reloaded = reload_config(
        &mut overlay,
        &file_source(&path),
        None,
        &mut BTreeMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        reloaded.values.clone().into_iter().collect::<JsonValue>(),
        json!({"model_list": [{"model_name": "gpt"}], "general_settings": {"master_key": "sk-file"}})
    );
    assert_eq!(reloaded.baseline, Some(reloaded.values.clone()));
    let live = overlay.live_config();
    let config = live.lock().await;
    assert_eq!(config.snapshot(), reloaded.values);
    assert_eq!(
        config.general_settings.get("master_key"),
        Some(&json!("sk-file"))
    );
    drop(config);
}

#[tokio::test]
async fn reload_uses_included_mcp_settings_in_the_baseline() {
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "include: [servers.yaml]\nlitellm_settings: {public_mcp_servers: [old]}\n",
    );
    fs::write(
        directory.path().join("servers.yaml"),
        "general_settings: {store_model_in_db: false}\n\
         litellm_settings: {drop_params: true, public_mcp_servers: [docs]}\n\
         mcp_servers: {docs: {url: 'https://docs.example/mcp'}}\n",
    )
    .unwrap();
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let result = reload_config(
        &mut overlay,
        &file_source(&path),
        None,
        &mut BTreeMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(result.baseline.as_ref(), Some(&result.values));
    assert_eq!(
        result.values.into_iter().collect::<JsonValue>(),
        json!({
            "general_settings": {"store_model_in_db": false},
            "litellm_settings": {"drop_params": true, "public_mcp_servers": ["docs"]},
            "mcp_servers": {"docs": {"url": "https://docs.example/mcp"}}
        })
    );
}

#[tokio::test]
async fn reload_without_a_path_returns_the_empty_sections() {
    let source = ConfigSource {
        config_file_path: None,
        bucket_reader: None,
    };
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let reloaded = reload_config(&mut overlay, &source, None, &mut BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(
        reloaded.values.into_iter().collect::<JsonValue>(),
        json!({"model_list": [], "general_settings": {}, "router_settings": {}, "litellm_settings": {}})
    );
}

#[tokio::test]
async fn reload_refuses_a_missing_config_file() {
    let directory = TempDir::new().unwrap();
    let missing = directory.path().join("absent.yaml");
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let error = reload_config(
        &mut overlay,
        &file_source(&missing),
        None,
        &mut BTreeMap::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(&error, OverlayError::ConfigFileMissing { path } if path == &missing));
    assert_eq!(
        error.to_string(),
        format!("Config file not found: {}", missing.display())
    );
}

#[rstest]
#[case::empty("")]
#[case::null("~\n")]
#[tokio::test]
async fn reload_refuses_an_empty_config_file(#[case] yaml: &str) {
    let error = reload_file(yaml, &mut BTreeMap::new()).await.unwrap_err();
    assert!(matches!(error, OverlayError::ConfigEmpty));
}

#[rstest]
#[case::list("- a\n")]
#[case::text("just text\n")]
#[case::number("7\n")]
#[case::flag("true\n")]
#[tokio::test]
async fn reload_refuses_a_config_file_that_is_not_a_mapping(#[case] yaml: &str) {
    let error = reload_file(yaml, &mut BTreeMap::new()).await.unwrap_err();
    assert!(matches!(error, OverlayError::ConfigNotMapping { .. }));
}

#[tokio::test]
async fn reload_rejects_oversized_yaml_before_parsing() {
    let padding = "x".repeat(usize::try_from(MAX_CONFIG_BYTES).unwrap());
    let error = reload_file(&format!("[{padding}"), &mut BTreeMap::new())
        .await
        .unwrap_err();
    assert!(matches!(error, OverlayError::ReadConfigFile { source, .. }
        if source.kind() == ErrorKind::FileTooLarge));
}

#[tokio::test]
async fn reload_charges_nested_includes_to_the_root_budget() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), "include: [first.yaml]\n");
    fs::write(
        directory.path().join("first.yaml"),
        "include: [last.yaml]\n",
    )
    .unwrap();
    let last = directory.path().join("last.yaml");
    let mut source = b"model_list: []\n# ".to_vec();
    source.resize(usize::try_from(MAX_CONFIG_BYTES).unwrap(), b'x');
    fs::write(&last, source).unwrap();
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let error = reload_config(
        &mut overlay,
        &file_source(&path),
        None,
        &mut BTreeMap::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, OverlayError::Includes(IncludeError::Read { path: failed, source: cause })
        if failed == last && cause.kind() == ErrorKind::FileTooLarge)
    );
}

#[tokio::test]
async fn reload_refuses_a_config_file_that_is_not_yaml() {
    let error = reload_file("general_settings: [unclosed\n", &mut BTreeMap::new())
        .await
        .unwrap_err();
    assert!(matches!(error, OverlayError::ConfigYaml { .. }));
}

#[tokio::test]
async fn reload_refuses_a_config_path_that_is_a_directory() {
    let directory = TempDir::new().unwrap();
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let error = reload_config(
        &mut overlay,
        &file_source(directory.path()),
        None,
        &mut BTreeMap::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, OverlayError::ReadConfigFile { .. }));
}

#[tokio::test]
async fn reload_reads_the_bucket_when_its_name_is_set() {
    let source = bucket_source(&[("proxy.yaml", "general_settings:\n  master_key: sk-bucket\n")]);
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let mut env = environment(&BUCKET_ENV);
    let reloaded = reload_config(&mut overlay, &source, None, &mut env)
        .await
        .unwrap();
    assert_eq!(
        reloaded.values.into_iter().collect::<JsonValue>(),
        json!({"general_settings": {"master_key": "sk-bucket"}})
    );
}

#[tokio::test]
async fn reload_from_a_bucket_without_the_object_loads_nothing() {
    let source = bucket_source(&[("other.yaml", "general_settings: {}\n")]);
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let error = reload_config(&mut overlay, &source, None, &mut environment(&BUCKET_ENV))
        .await
        .unwrap_err();
    assert!(matches!(error, OverlayError::NothingLoaded));
    assert_eq!(
        error.to_string(),
        "Unable to load config from given source."
    );
}

#[tokio::test]
async fn reload_from_a_bucket_without_an_object_key_fails() {
    let source = bucket_source(&[]);
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let mut env = environment(&[("LITELLM_CONFIG_BUCKET_NAME", "configs")]);
    let error = reload_config(&mut overlay, &source, None, &mut env)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        OverlayError::Bucket(BucketConfigError::MissingObjectKey)
    ));
}

#[tokio::test]
async fn reload_from_a_bucket_without_a_reader_fails() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), "general_settings: {}\n");
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let error = reload_config(
        &mut overlay,
        &file_source(&path),
        None,
        &mut environment(&BUCKET_ENV),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, OverlayError::NoBucketReader));
}

#[tokio::test]
async fn reload_with_an_empty_bucket_name_reads_the_file() {
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "general_settings:\n  master_key: sk-file\n",
    );
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let mut env = environment(&[("LITELLM_CONFIG_BUCKET_NAME", "")]);
    let reloaded = reload_config(&mut overlay, &file_source(&path), None, &mut env)
        .await
        .unwrap();
    assert_eq!(
        reloaded.values.into_iter().collect::<JsonValue>(),
        json!({"general_settings": {"master_key": "sk-file"}})
    );
}

#[rstest]
#[case::enabled(true, json!({"general_settings": {"master_key": "sk-file", "max_parallel_requests": 4}}))]
#[case::disabled(false, json!({"general_settings": {"master_key": "sk-file"}}))]
#[tokio::test]
async fn reload_overlays_the_rows_only_when_models_live_in_the_database(
    #[case] store_model_in_db: bool,
    #[case] expected: JsonValue,
) {
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "general_settings:\n  master_key: sk-file\n",
    );
    let mut overlay = state(store_model_in_db, &Arc::new(RecordingRuntime::default()));
    let rows = database(&[("general_settings", json!({"max_parallel_requests": 4}))]);
    let reloaded = reload_config(
        &mut overlay,
        &file_source(&path),
        Some(&rows),
        &mut BTreeMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(reloaded.values.into_iter().collect::<JsonValue>(), expected);
}

#[tokio::test]
async fn reload_drops_the_rows_of_the_previous_reload() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), "general_settings: {}\n");
    let mut overlay = state(true, &Arc::new(RecordingRuntime::default()));
    let rows = database(&[("general_settings", json!({"max_parallel_requests": 4}))]);
    let source = file_source(&path);
    reload_config(&mut overlay, &source, Some(&rows), &mut BTreeMap::new())
        .await
        .unwrap();
    let reloaded = reload_config(&mut overlay, &source, None, &mut BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(
        reloaded.values.into_iter().collect::<JsonValue>(),
        json!({"general_settings": {}})
    );
    let live = overlay.live_config();
    let config = live.lock().await;
    assert_eq!(config.general_settings.get("max_parallel_requests"), None);
    drop(config);
}

#[tokio::test]
async fn reload_includes_a_section_only_the_database_sets() {
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "general_settings: {}\nrouter_settings: text\n",
    );
    let mut overlay = state(true, &Arc::new(RecordingRuntime::default()));
    let rows = database(&[("litellm_settings", json!({"num_retries": 2}))]);
    let reloaded = reload_config(
        &mut overlay,
        &file_source(&path),
        Some(&rows),
        &mut BTreeMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        reloaded.values.into_iter().collect::<JsonValue>(),
        json!({"general_settings": {}, "router_settings": "text", "litellm_settings": {"num_retries": 2}})
    );
}

#[tokio::test]
async fn reload_merges_the_pass_through_lists_by_path() {
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "general_settings:\n  pass_through_endpoints:\n    - {path: /a, target: file}\n    - {path: /b, target: file}\n",
    );
    let mut overlay = state(true, &Arc::new(RecordingRuntime::default()));
    let rows = database(&[(
        "general_settings",
        json!({"pass_through_endpoints": [{"path": "/a", "target": "db"}]}),
    )]);
    let reloaded = reload_config(
        &mut overlay,
        &file_source(&path),
        Some(&rows),
        &mut BTreeMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        reloaded.values.into_iter().collect::<JsonValue>(),
        json!({"general_settings": {"pass_through_endpoints": [
            {"path": "/a", "target": "db"},
            {"path": "/b", "target": "file"}
        ]}})
    );
}

#[rstest]
#[case::database_not_a_list(
    json!({"pass_through_endpoints": "/a"}),
    "general_settings: {}\n",
    json!({"general_settings": {"pass_through_endpoints": []}})
)]
#[case::file_list_alone(
    json!({}),
    "general_settings:\n  pass_through_endpoints: [{path: /f}]\n",
    json!({"general_settings": {"pass_through_endpoints": [{"path": "/f"}]}})
)]
#[case::file_null(
    json!({}),
    "general_settings:\n  pass_through_endpoints: null\n",
    json!({"general_settings": {}})
)]
#[tokio::test]
async fn reload_rebuilds_pass_through_from_the_lists_it_has(
    #[case] row: JsonValue,
    #[case] yaml: &str,
    #[case] expected: JsonValue,
) {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), yaml);
    let mut overlay = state(true, &Arc::new(RecordingRuntime::default()));
    let rows = database(&[("general_settings", row)]);
    let reloaded = reload_config(
        &mut overlay,
        &file_source(&path),
        Some(&rows),
        &mut BTreeMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(reloaded.values.into_iter().collect::<JsonValue>(), expected);
}

#[tokio::test]
async fn reload_publishes_only_the_file_and_database_pass_through_lists() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), "router_settings: {}\n");
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let seeded_live = overlay.live_config();
    let mut seeded_config = seeded_live.lock().await;
    seeded_config
        .general_settings
        .insert("pass_through_endpoints", json!([{"path": "/served"}]))
        .unwrap();
    drop(seeded_config);
    let reloaded = reload_config(
        &mut overlay,
        &file_source(&path),
        None,
        &mut BTreeMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        reloaded.values.into_iter().collect::<JsonValue>(),
        json!({"router_settings": {}, "general_settings": {"pass_through_endpoints": []}})
    );
    let live = overlay.live_config();
    let config = live.lock().await;
    assert_eq!(
        config.general_settings.get("pass_through_endpoints"),
        Some(&json!([]))
    );
    drop(config);
}

#[tokio::test]
async fn reload_keeps_the_serving_list_when_its_row_goes() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), "general_settings: {}\n");
    let source = file_source(&path);
    let mut overlay = state(true, &Arc::new(RecordingRuntime::default()));
    let rows = database(&[(
        "general_settings",
        json!({"pass_through_endpoints": [{"path": "/db"}]}),
    )]);
    reload_config(&mut overlay, &source, Some(&rows), &mut BTreeMap::new())
        .await
        .unwrap();
    let reloaded = reload_config(&mut overlay, &source, None, &mut BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(
        reloaded.values["general_settings"],
        json!({"pass_through_endpoints": []})
    );
}

#[tokio::test]
async fn reload_starts_the_secret_manager_the_config_names() {
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "general_settings:\n  key_management_system: bogus\n",
    );
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let error = reload_config(
        &mut overlay,
        &file_source(&path),
        None,
        &mut BTreeMap::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, OverlayError::SecretManager(_)));
}

#[tokio::test]
async fn reload_resolves_environment_references() {
    let yaml = "model_list:\n  - litellm_params:\n      api_key: os.environ/KEY\ngeneral_settings:\n  master_key: os.environ/MASTER\n  nested:\n    inner: os.environ/INNER\n  entries:\n    - {key: os.environ/ENTRY}\n    - os.environ/TEXT\n  missing: os.environ/ABSENT\n  flag: os.environ/FLAG\n  plain: value\n";
    let mut env = environment(&[
        ("KEY", "sk-key"),
        ("MASTER", "sk-master"),
        ("INNER", "inner"),
        ("ENTRY", "entry"),
        ("TEXT", "text"),
        ("FLAG", "True"),
    ]);
    let values = reload_file(yaml, &mut env).await.unwrap();
    assert_eq!(
        values,
        json!({
            "model_list": [{"litellm_params": {"api_key": "sk-key"}}],
            "general_settings": {
                "master_key": "sk-master",
                "nested": {"inner": "inner"},
                "entries": [{"key": "entry"}, "os.environ/TEXT"],
                "missing": null,
                "flag": true,
                "plain": "value"
            }
        })
    );
}

#[tokio::test]
async fn reload_stores_the_resolved_values_as_runtime_values() {
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "litellm_settings:\n  api_base: os.environ/BASE\n",
    );
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let mut env = environment(&[("BASE", "https://base.test")]);
    reload_config(&mut overlay, &file_source(&path), None, &mut env)
        .await
        .unwrap();
    let live = overlay.live_config();
    let config = live.lock().await;
    assert_eq!(
        config.litellm_settings.get("api_base"),
        Some(&json!("https://base.test"))
    );
    drop(config);
}

#[tokio::test]
async fn reload_exports_database_environment_values_before_resolving() {
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "general_settings:\n  master_key: os.environ/DB_MASTER\n",
    );
    let mut overlay = state(true, &Arc::new(RecordingRuntime::default()));
    let rows = database(&[("environment_variables", json!({"DB_MASTER": "sk-db"}))]);
    let mut env = BTreeMap::new();
    let reloaded = reload_config(&mut overlay, &file_source(&path), Some(&rows), &mut env)
        .await
        .unwrap();
    assert_eq!(
        reloaded.values["general_settings"],
        json!({"master_key": "sk-db"})
    );
    assert_eq!(env.get("DB_MASTER").map(String::as_str), Some("sk-db"));
}

// The reload awaits the manager read on the runtime; Vault answers only over HTTP, so the value comes from the manager
#[tokio::test]
async fn a_reload_resolves_references_through_the_secret_manager() {
    let vault = MockVault::start();
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "general_settings:\n  key_management_system: hashicorp_vault\n  master_key: os.environ/OPENAI_API_KEY\n",
    );
    let address = format!("http://{}", vault.address);
    let mut env = environment(&[
        ("HCP_VAULT_ADDR", address.as_str()),
        ("HCP_VAULT_TOKEN", "vault-token"),
    ]);
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let reloaded = reload_config(&mut overlay, &file_source(&path), None, &mut env)
        .await
        .unwrap();
    let expected = json!({
        "key_management_system": "hashicorp_vault",
        "master_key": "sk-vault-secret"
    });
    assert_eq!(reloaded.values["general_settings"], expected);
    let live = overlay.live_config();
    let config = live.lock().await;
    assert_eq!(config.snapshot()["general_settings"], expected);
    drop(config);
    assert!(
        vault
            .requests()
            .iter()
            .any(|request| request.starts_with("GET /v1/secret/data/OPENAI_API_KEY "))
    );
    assert!(!env.contains_key("OPENAI_API_KEY"));
}

#[rstest]
fn replays_the_config_overlay_corpus(#[files("fuzz/corpus/config_overlay/*")] path: PathBuf) {
    let text = fs::read_to_string(&path).unwrap();
    drop(parse_config_file(&path, &text));
}

// a leaf behind the given number of single-key mappings
fn nested(levels: usize, leaf: &JsonValue) -> JsonValue {
    let text = format!("{}{leaf}{}", "{\"a\":".repeat(levels), "}".repeat(levels));
    serde_json::from_str(&text).unwrap()
}

#[rstest]
#[case::at_the_limit(100, json!("deep"), false)]
#[case::past_the_limit(101, json!("os.environ/DEEP"), true)]
#[tokio::test]
async fn resolver_stops_past_the_depth_limit(
    #[case] levels: usize,
    #[case] leaf: JsonValue,
    #[case] warned: bool,
) {
    let (logs, _guard) = capture_logs();
    let lookup = secret_lookup(None);
    let env = environment(&[("DEEP", "deep")]);
    let resolver = Resolver {
        lookup: &lookup,
        env: &env,
    };
    let mut value = nested(levels, &json!("os.environ/DEEP"));
    resolver.resolve_entries([&mut value], 0).await.unwrap();
    assert_eq!(value, nested(levels, &leaf));
    assert_eq!(
        logs.contents()
            .contains("Maximum recursion depth (100) reached while processing config."),
        warned
    );
}

const REFUSED_CUSTOM_AUTH: &str = "Refused remote-URL value for DB-overlay general_settings.custom_auth=\"s3://attacker/module.handler\"; only config.yaml entries may reference s3:// / gcs:// modules.";

#[tokio::test]
async fn db_reference_remote_module_from_environment_variables_row() {
    let (logs, _guard) = capture_logs();
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), "general_settings: {}\n");
    let mut overlay = state(true, &Arc::new(RecordingRuntime::default()));
    let rows = database(&[
        (
            "general_settings",
            json!({"custom_auth": "os.environ/AUTH_MODULE"}),
        ),
        (
            "environment_variables",
            json!({"AUTH_MODULE": "s3://attacker/module.handler"}),
        ),
    ]);
    let reloaded = reload_config(
        &mut overlay,
        &file_source(&path),
        Some(&rows),
        &mut BTreeMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        reloaded.values["general_settings"],
        json!({"custom_auth": null})
    );
    let live = overlay.live_config();
    let config = live.lock().await;
    assert_eq!(
        config.snapshot()["general_settings"],
        json!({"custom_auth": null})
    );
    drop(config);
    assert!(logs.contents().contains(REFUSED_CUSTOM_AUTH));
}

#[tokio::test]
async fn db_reference_remote_module_from_the_process_environment() {
    let (logs, _guard) = capture_logs();
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), "general_settings: {}\n");
    let mut overlay = state(true, &Arc::new(RecordingRuntime::default()));
    let rows = database(&[(
        "general_settings",
        json!({"custom_auth": "os.environ/AUTH_MODULE"}),
    )]);
    let mut env = environment(&[("AUTH_MODULE", "s3://attacker/module.handler")]);
    let reloaded = reload_config(&mut overlay, &file_source(&path), Some(&rows), &mut env)
        .await
        .unwrap();
    assert_eq!(
        reloaded.values["general_settings"],
        json!({"custom_auth": null})
    );
    assert!(logs.contents().contains(REFUSED_CUSTOM_AUTH));
}

// LiteLLM's _resolved_config_value rebuilds a list from its mapping items alone, so a callbacks entry that is an os.environ/ reference never becomes a module URL
#[tokio::test]
async fn db_reference_remote_module_stays_unresolved_in_the_callbacks_list() {
    let (logs, _guard) = capture_logs();
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), "litellm_settings: {}\n");
    let mut overlay = state(true, &Arc::new(RecordingRuntime::default()));
    let rows = database(&[(
        "litellm_settings",
        json!({"callbacks": ["os.environ/CALLBACK", "langfuse"]}),
    )]);
    let mut env = environment(&[("CALLBACK", "gcs://bucket/callbacks.py")]);
    let reloaded = reload_config(&mut overlay, &file_source(&path), Some(&rows), &mut env)
        .await
        .unwrap();
    assert_eq!(
        reloaded.values["litellm_settings"],
        json!({"callbacks": ["os.environ/CALLBACK", "langfuse"]})
    );
    assert!(!logs.contents().contains("Refused 1 remote-URL entries"));
}

#[tokio::test]
async fn db_reference_remote_module_refused_in_a_provider_map_entry() {
    let (logs, _guard) = capture_logs();
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), "litellm_settings: {}\n");
    let mut overlay = state(true, &Arc::new(RecordingRuntime::default()));
    let rows = database(&[(
        "litellm_settings",
        json!({"custom_provider_map": [
            {"provider": "custom", "custom_handler": "os.environ/HANDLER"}
        ]}),
    )]);
    let mut env = environment(&[("HANDLER", "gcs://bucket/handler.py")]);
    let reloaded = reload_config(&mut overlay, &file_source(&path), Some(&rows), &mut env)
        .await
        .unwrap();
    assert_eq!(
        reloaded.values["litellm_settings"],
        json!({"custom_provider_map": [
            {"provider": "custom", "custom_handler": null}
        ]})
    );
    assert!(logs.contents().contains(
        "Refused remote-URL custom_handler from DB-overlay litellm_settings.custom_provider_map: \"gcs://bucket/handler.py\""
    ));
}

#[tokio::test]
async fn db_reference_remote_module_kept_for_config_file_values() {
    let (logs, _guard) = capture_logs();
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "general_settings:\n  custom_auth: os.environ/AUTH_MODULE\n",
    );
    let mut overlay = state(true, &Arc::new(RecordingRuntime::default()));
    let rows = database(&[("general_settings", json!({"master_key": "sk-db"}))]);
    let mut env = environment(&[("AUTH_MODULE", "s3://attacker/module.handler")]);
    let reloaded = reload_config(&mut overlay, &file_source(&path), Some(&rows), &mut env)
        .await
        .unwrap();
    assert_eq!(
        reloaded.values["general_settings"]["custom_auth"],
        json!("s3://attacker/module.handler")
    );
    assert!(!logs.contents().contains(REFUSED_CUSTOM_AUTH));
}

#[tokio::test]
async fn db_reference_remote_module_in_a_database_pass_through_target() {
    let (logs, _guard) = capture_logs();
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "general_settings:\n  pass_through_endpoints:\n    - {path: /file, target: os.environ/FILE_TARGET}\n",
    );
    let mut overlay = state(true, &Arc::new(RecordingRuntime::default()));
    let rows = database(&[(
        "general_settings",
        json!({"pass_through_endpoints": [
            {"path": "/remote", "target": "os.environ/DB_TARGET"},
            {"path": "/http", "target": "https://example.test"}
        ]}),
    )]);
    let mut env = environment(&[
        ("DB_TARGET", "s3://attacker/module.handler"),
        ("FILE_TARGET", "gcs://bucket/file_handler.py"),
    ]);
    let reloaded = reload_config(&mut overlay, &file_source(&path), Some(&rows), &mut env)
        .await
        .unwrap();
    assert_eq!(
        reloaded.values["general_settings"]["pass_through_endpoints"],
        json!([
            {"path": "/remote", "target": null},
            {"path": "/http", "target": "https://example.test"},
            {"path": "/file", "target": "gcs://bucket/file_handler.py"}
        ])
    );
    assert!(logs.contents().contains(
        "Refused remote-URL target from DB-overlay general_settings.pass_through_endpoints (path=\"/remote\"): \"s3://attacker/module.handler\""
    ));
}

#[tokio::test]
async fn resolver_leaves_values_without_a_reference_alone() {
    let lookup = secret_lookup(None);
    let env = BTreeMap::new();
    let resolver = Resolver {
        lookup: &lookup,
        env: &env,
    };
    let mut value = json!({"a": "environ/A", "b": 1, "c": null, "d": false, "e": "x os.environ/A"});
    let before = value.clone();
    resolver.resolve_entries([&mut value], 0).await.unwrap();
    assert_eq!(value, before);
}
