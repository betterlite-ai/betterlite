use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::ConfigValue;

const SETTINGS_SECTION: &str = "litellm_settings";
const FILTER_SETTING: &str = "mcp_semantic_tool_filter";
const ENABLED_SETTING: &str = "enabled";

pub fn block(config: &Config) -> Option<&ConfigValue> {
    match config.document.values.get(SETTINGS_SECTION) {
        Some(ConfigValue::Object(settings)) => settings.get(FILTER_SETTING),
        Some(
            ConfigValue::Null
            | ConfigValue::Bool(_)
            | ConfigValue::Number(_)
            | ConfigValue::Text(_)
            | ConfigValue::List(_),
        )
        | None => None,
    }
}

pub fn enabled(block: Option<&ConfigValue>) -> bool {
    match block {
        Some(ConfigValue::Object(fields)) => {
            matches!(fields.get(ENABLED_SETTING), Some(ConfigValue::Bool(true)))
        }
        Some(
            ConfigValue::Null
            | ConfigValue::Bool(_)
            | ConfigValue::Number(_)
            | ConfigValue::Text(_)
            | ConfigValue::List(_),
        )
        | None => false,
    }
}
