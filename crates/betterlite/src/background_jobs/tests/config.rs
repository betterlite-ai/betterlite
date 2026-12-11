use std::collections::BTreeMap;
use std::path::Path;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::{Section, SettingsStore};

use crate::background_jobs::{RESET_BUDGET_JOB_ID, UPDATE_SPEND_JOB_ID};
use crate::db_config_overlay::source::parse_config_file;
use crate::db_config_overlay::state::settings_mapping;

use super::support::{harness, period, registered};

const SHIPPED_TIMING: &str = "\
general_settings:
  proxy_budget_rescheduler_min_time: 60
  proxy_budget_rescheduler_max_time: 64
  proxy_batch_write_at: 1
  disable_reset_budget: false
";

// the reload path: the file parses as a mapping and its general_settings fill the store
fn store_from_config_file(source: &str) -> SettingsStore {
    let loaded = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .expect("the shipped timing keys load");
    assert_eq!(
        loaded
            .sections
            .background_job_settings
            .proxy_budget_rescheduler_min_time,
        Some(60)
    );
    let file_config = parse_config_file(Path::new("proxy_server_config.yaml"), source)
        .expect("the shipped config parses");
    let mut store = SettingsStore::from(Section::GeneralSettings);
    store.load_yaml(settings_mapping(file_config.get("general_settings")));
    store
}

#[tokio::test(start_paused = true)]
async fn the_config_files_timing_values_reach_the_registered_jobs() {
    let mut harness = harness();
    harness.settings = store_from_config_file(SHIPPED_TIMING);
    let lowest_draw = registered(&harness, 0).await;
    assert_eq!(Some(60), period(&lowest_draw, RESET_BUDGET_JOB_ID));
    assert_eq!(Some(1), period(&lowest_draw, UPDATE_SPEND_JOB_ID));
    let highest_draw = registered(&harness, u64::MAX).await;
    assert_eq!(Some(64), period(&highest_draw, RESET_BUDGET_JOB_ID));
    assert_eq!(Some(6), period(&highest_draw, UPDATE_SPEND_JOB_ID));
}
