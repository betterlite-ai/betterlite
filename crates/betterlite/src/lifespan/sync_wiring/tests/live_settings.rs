use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::{JsonValue, SettingsStore};
use tokio::sync::Mutex as AsyncMutex;

use super::super::jobs::live_general_settings;
use super::world;
use crate::db_config_overlay::state::OverlayState;

const CHANGED_KEY: &str = "maximum_spend_logs_retention_period";

async fn bound_settings(overlay: &Arc<AsyncMutex<OverlayState>>) -> SettingsStore {
    let live = overlay.lock().await.live_config();
    live.lock().await.general_settings.clone()
}

#[tokio::test]
async fn live_general_settings_answer_the_overlay_general_settings() {
    let world = world();
    let reader = live_general_settings(Arc::clone(&world.overlay.state));
    let answered = reader().await;
    assert!(answered.get("pass_through_endpoints").is_some());
    assert_eq!(answered, bound_settings(&world.overlay.state).await);
}

#[tokio::test]
async fn live_general_settings_answer_a_change_made_after_the_reader_was_built() {
    let world = world();
    let reader = live_general_settings(Arc::clone(&world.overlay.state));
    assert_eq!(reader().await.get(CHANGED_KEY), None);
    let live = world.overlay.state.lock().await.live_config();
    let changed = BTreeMap::from([(CHANGED_KEY.to_owned(), JsonValue::from("7d"))]);
    live.lock()
        .await
        .general_settings
        .apply_runtime_values(changed);
    let answered = reader().await;
    assert_eq!(answered.get(CHANGED_KEY), Some(&JsonValue::from("7d")));
    assert!(answered.get("pass_through_endpoints").is_some());
}

#[tokio::test]
async fn live_general_settings_answer_the_store_a_reload_binds() {
    let world = world();
    let reader = live_general_settings(Arc::clone(&world.overlay.state));
    let mut replacement = bound_settings(&world.overlay.state).await;
    replacement.load_yaml(BTreeMap::from([(
        CHANGED_KEY.to_owned(),
        JsonValue::from("1d"),
    )]));
    let live = world.overlay.state.lock().await.live_config();
    live.lock().await.general_settings = replacement.clone();
    assert_eq!(reader().await, replacement);
}
