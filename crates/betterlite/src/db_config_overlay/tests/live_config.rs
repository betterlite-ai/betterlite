use std::collections::BTreeMap;
use std::sync::Arc;

use tempfile::TempDir;

use super::support::{
    RecordingRuntime, database, file_source, json, reload_config, state, write_config,
};

#[tokio::test]
async fn live_config_reload_is_visible_through_the_shared_arc() {
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "general_settings:\n  master_key: sk-file\n",
    );
    let mut overlay = state(true, &Arc::new(RecordingRuntime::default()));
    let shared = overlay.live_config();
    assert!(Arc::ptr_eq(&shared, &overlay.config));
    {
        let config = shared.lock().await;
        assert_eq!(config.general_settings.get("max_parallel_requests"), None);
        drop(config);
    }
    let rows = database(&[("general_settings", json!({"max_parallel_requests": 4}))]);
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
        json!({"master_key": "sk-file", "max_parallel_requests": 4})
    );
    let config = shared.lock().await;
    assert_eq!(
        config.general_settings.get("max_parallel_requests"),
        Some(&json!(4))
    );
    drop(config);
}

#[tokio::test]
async fn live_config_write_through_the_arc_feeds_the_next_reload() {
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "general_settings:\n  master_key: sk-file\n",
    );
    let mut overlay = state(false, &Arc::new(RecordingRuntime::default()));
    let shared = overlay.live_config();
    {
        let mut config = shared.lock().await;
        config.store_model_in_db = true;
        drop(config);
    }
    let rows = database(&[("general_settings", json!({"max_parallel_requests": 4}))]);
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
        json!({"master_key": "sk-file", "max_parallel_requests": 4})
    );
    let config = shared.lock().await;
    assert_eq!(
        config.general_settings.get("max_parallel_requests"),
        Some(&json!(4))
    );
    drop(config);
}
