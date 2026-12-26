#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::PublicGroupConfigWriter as _;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use tokio::sync::Mutex as AsyncMutex;

use super::LiveConfigWriter;

fn writer(file: &Path, snapshot: &str) -> LiveConfigWriter {
    let mut state = ProxyConfigState::new(file.to_path_buf(), false);
    let values: BTreeMap<String, JsonValue> = serde_json::from_str(snapshot).unwrap();
    state.replace_snapshot(&values);
    LiveConfigWriter {
        config: Arc::new(AsyncMutex::new(state)),
        database: None,
    }
}

#[tokio::test]
async fn without_a_database_the_list_is_written_into_the_config_file() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("config.yaml");
    let live = writer(
        &file,
        r#"{"litellm_settings":{"drop_params":true},"model_list":[]}"#,
    );
    live.save_public_groups(&[String::from("agent-1"), String::from("agent-2")])
        .await
        .unwrap();
    let written: BTreeMap<String, JsonValue> =
        serde_saphyr::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    let expected: BTreeMap<String, JsonValue> = serde_json::from_str(
        r#"{"litellm_settings":{"drop_params":true,"public_agent_groups":["agent-1","agent-2"]},"model_list":[]}"#,
    )
    .unwrap();
    assert_eq!(written, expected);
}

#[tokio::test]
async fn a_litellm_settings_value_that_is_not_an_object_fails_before_any_write() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("config.yaml");
    let live = writer(&file, r#"{"litellm_settings":5}"#);
    let failure = live
        .save_public_groups(&[String::from("agent-1")])
        .await
        .unwrap_err();
    assert_eq!(
        failure.to_string(),
        "litellm_settings must be an object, got 5"
    );
    assert!(!file.exists());
}
