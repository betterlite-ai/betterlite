use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_config::types::Config;

use crate::background_jobs::model_info::ModelInfoRefreshInputs;
use crate::background_jobs::{
    MODEL_INFO_REFRESH_JOB_ID, ModelInfoRefresh, PERIODIC_RELOAD_JOB_ID, RELOAD_MCP_SERVERS_JOB_ID,
    RELOAD_SEARCH_TOOLS_JOB_ID, RESET_BUDGET_JOB_ID, UPDATE_SPEND_JOB_ID,
    register_model_info_refresh,
};
use crate::db_config_overlay::source::parse_config_file;
use crate::db_config_overlay::state::settings_mapping;
use crate::job_scheduler::{Clock, ProxyScheduler};

use super::support::{FixedClock, harness, noop_job, period, registered};

const SHIPPED_TIMING: &str = "\
general_settings:
  proxy_budget_rescheduler_min_time: 60
  proxy_budget_rescheduler_max_time: 64
  proxy_batch_write_at: 1
  disable_reset_budget: false
";

const RELOAD_VALUES: &str = "\
general_settings:
  disable_model_info_refresh: true
  proxy_config_reload_interval_seconds: 45
";

// the reload path: the loader claims the keys, and the file's general_settings fill the store
fn config_and_store(source: &str) -> (Config, SettingsStore) {
    let loaded = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .expect("the shipped background job keys load");
    let file_config = parse_config_file(Path::new("proxy_server_config.yaml"), source)
        .expect("the shipped config parses");
    let mut store = SettingsStore::from(Section::GeneralSettings);
    store.load_yaml(settings_mapping(file_config.get("general_settings")));
    (loaded, store)
}

#[tokio::test(start_paused = true)]
async fn the_config_files_timing_values_reach_the_registered_jobs() {
    let (loaded, store) = config_and_store(SHIPPED_TIMING);
    assert_eq!(
        loaded
            .sections
            .background_job_settings
            .proxy_budget_rescheduler_min_time,
        Some(60)
    );
    let mut harness = harness();
    harness.settings = store;
    let lowest_draw = registered(&harness, 0).await;
    assert_eq!(Some(60), period(&lowest_draw, RESET_BUDGET_JOB_ID));
    assert_eq!(Some(1), period(&lowest_draw, UPDATE_SPEND_JOB_ID));
    let highest_draw = registered(&harness, u64::MAX).await;
    assert_eq!(Some(64), period(&highest_draw, RESET_BUDGET_JOB_ID));
    assert_eq!(Some(6), period(&highest_draw, UPDATE_SPEND_JOB_ID));
}

#[tokio::test(start_paused = true)]
async fn the_config_files_refresh_flag_and_reload_interval_reach_the_registered_jobs() {
    let (loaded, store) = config_and_store(RELOAD_VALUES);
    assert_eq!(
        loaded
            .sections
            .background_job_settings
            .disable_model_info_refresh,
        Some(true)
    );
    assert_eq!(
        loaded
            .sections
            .background_job_settings
            .proxy_config_reload_interval_seconds,
        Some(JsonValue::from(45_i32))
    );
    let mut harness = harness();
    harness.settings = store;
    let scheduler = registered(&harness, 0).await;
    assert_eq!(Some(45), period(&scheduler, PERIODIC_RELOAD_JOB_ID));
    assert_eq!(Some(45), period(&scheduler, RELOAD_SEARCH_TOOLS_JOB_ID));
    assert_eq!(Some(45), period(&scheduler, RELOAD_MCP_SERVERS_JOB_ID));
    let clock: Arc<dyn Clock> = Arc::<FixedClock>::clone(&harness.clock);
    let mut proxy = ProxyScheduler::new(harness.defaults, Arc::clone(&clock));
    let inputs = ModelInfoRefreshInputs {
        clock,
        defaults: harness.defaults,
        general_settings: harness.settings,
        refresh: noop_job(),
    };
    let refresh = register_model_info_refresh(Some(&mut proxy), inputs).unwrap();
    assert!(matches!(refresh, ModelInfoRefresh::Disabled));
    assert!(proxy.get_job(MODEL_INFO_REFRESH_JOB_ID).is_none());
}
