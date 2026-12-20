#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_reset_policy::rollover::RolloverPolicy;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

use super::rollover_reader;

#[tokio::test]
async fn db_override_budget_rollover() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let configured_on = rollover_reader(Arc::clone(&overrides), true);
    let configured_off = rollover_reader(Arc::clone(&overrides), false);
    assert_eq!(configured_on().await, RolloverPolicy { enabled: true });
    assert_eq!(configured_off().await, RolloverPolicy { enabled: false });
    overrides.set("budget_rollover", JsonValue::Bool(true));
    assert_eq!(configured_off().await, RolloverPolicy { enabled: true });
    overrides.set("budget_rollover", JsonValue::Bool(false));
    assert_eq!(configured_on().await, RolloverPolicy { enabled: false });
    overrides.set("budget_rollover", JsonValue::String("true".to_owned()));
    assert_eq!(configured_on().await, RolloverPolicy { enabled: false });
}
