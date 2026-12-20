use std::convert::Infallible;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_reset_policy::rollover::RolloverPolicy;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

use crate::background_jobs::adapters::reset_phases::RolloverReader;
use crate::job_scheduler::BoxFuture;

mod tests;

// litellm.budget_rollover is read on every run: a stored safe-key override wins, else the value loaded from the config file.
#[must_use]
pub fn rollover_reader(overrides: Arc<RuntimeOverrides>, configured: bool) -> RolloverReader {
    Arc::new(move || -> BoxFuture<'static, RolloverPolicy> {
        let store = Arc::clone(&overrides);
        Box::pin(async move {
            let enabled = store.current("budget_rollover", &configured, |value| {
                Ok::<bool, Infallible>(matches!(value, JsonValue::Bool(true)))
            });
            RolloverPolicy { enabled }
        })
    })
}
