use betterlite_db::spend_partitions::calendar::PartitionInterval;
use betterlite_db::spend_retention::batches::settings::SettingValue;

use crate::loader::ConfigError;

pub(super) const SWITCH_PATH: &str = "general_settings.use_spend_logs_partitioning";

// litellm declares the switch as bool | None, so only a boolean or a null loads and everything else names the field
pub(super) fn load_switch(
    configured: Option<SettingValue>,
) -> Result<Option<SettingValue>, ConfigError> {
    match configured {
        None => Ok(None),
        Some(flag @ SettingValue::Flag(_)) => Ok(Some(flag)),
        Some(SettingValue::Number(_) | SettingValue::Text(_) | SettingValue::Nested(_)) => {
            Err(ConfigError::InvalidScalar {
                path: SWITCH_PATH.to_owned(),
                value: false,
            })
        }
    }
}

// an unrecognized SPEND_LOG_PARTITION_INTERVAL warns and uses day, as SpendLogsPartitionManager.__init__ does
pub(super) fn partition_interval(value: Option<&str>) -> PartitionInterval {
    let Some(text) = value.filter(|text| !text.is_empty()) else {
        return PartitionInterval::Day;
    };
    let Some(interval) = PartitionInterval::from_name(text) else {
        tracing::warn!(
            "Invalid SPEND_LOG_PARTITION_INTERVAL {text:?}, falling back to 'day'; supported values are day, week and month"
        );
        return PartitionInterval::Day;
    };
    interval
}
