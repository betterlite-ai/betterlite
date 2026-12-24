use betterlite_db::spend_retention::batches::settings::SettingValue;

use super::environment;
use crate::loader::{ConfigError, ConfigLoader};
use crate::spend_storage::ENV_PRECREATE_AHEAD;
use crate::types::Config;

const SPEND_KEYS: &str = "litellm_settings:
  cold_storage_custom_logger: s3_v2
general_settings:
  store_prompts_in_spend_logs: true
  disable_spend_logs: true
  maximum_spend_logs_retention_period: 30d
  maximum_spend_logs_cleanup_cron: \"0 3 * * *\"
  maximum_spend_logs_retention_interval: 1d
";

fn loaded(source: &str, pairs: &[(&str, &str)]) -> Result<Config, ConfigError> {
    ConfigLoader {
        lookup: environment(pairs),
    }
    .load(source)
}

fn unsupported_paths(source: &str) -> Vec<String> {
    match loaded(source, &[]) {
        Err(ConfigError::Unsupported { paths }) => paths,
        Err(error) => panic!("expected an unsupported key, got {error}"),
        Ok(_) => panic!("the unknown key should stop the load"),
    }
}

#[test]
fn loader_loads_the_spend_storage_keys() {
    let config = loaded(SPEND_KEYS, &[]).unwrap();
    let spend_storage = &config.sections.spend_storage;
    assert_eq!(
        spend_storage.cold_storage_custom_logger.as_deref(),
        Some("s3_v2")
    );
    assert!(spend_storage.store_prompts_in_spend_logs);
    assert_eq!(spend_storage.disable_spend_logs, Some(true));
    assert_eq!(
        spend_storage.retention.general.spend_logs_retention,
        Some(SettingValue::Text("30d".to_owned()))
    );
}

#[test]
fn loader_refuses_an_unknown_general_settings_key_beside_them() {
    let source = format!("{SPEND_KEYS}  vendor_flag: 1\n");
    assert_eq!(
        unsupported_paths(&source),
        vec!["general_settings.vendor_flag".to_owned()]
    );
}

#[test]
fn loader_refuses_an_unknown_litellm_settings_key_beside_them() {
    let source = SPEND_KEYS.replace(
        "  cold_storage_custom_logger: s3_v2\n",
        "  cold_storage_custom_logger: s3_v2\n  vendor_flag: 1\n",
    );
    assert_eq!(
        unsupported_paths(&source),
        vec!["litellm_settings.vendor_flag".to_owned()]
    );
}

#[test]
fn loader_refuses_a_bad_partition_look_ahead() {
    let Err(error) = loaded(SPEND_KEYS, &[(ENV_PRECREATE_AHEAD, "soon")]) else {
        panic!("a look-ahead that is not a number should stop the load");
    };
    assert!(matches!(error, ConfigError::Environment { .. }), "{error}");
    assert!(error.to_string().contains(ENV_PRECREATE_AHEAD), "{error}");
}
