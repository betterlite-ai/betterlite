use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::ConfigValue;

const SETTINGS_SECTION: &str = "litellm_settings";
const FILTER_SETTING: &str = "mcp_semantic_tool_filter";
const ENABLED_SETTING: &str = "enabled";
const ENVIRONMENT_PREFIX: &str = "os.environ/";

#[must_use]
pub fn block(config: &Config) -> Option<&ConfigValue> {
    let section = config.document.values.get(SETTINGS_SECTION)?;
    match section {
        ConfigValue::Object(settings) => settings.get(FILTER_SETTING),
        ConfigValue::Null
        | ConfigValue::Bool(_)
        | ConfigValue::Number(_)
        | ConfigValue::Text(_)
        | ConfigValue::List(_) => None,
    }
}

#[must_use]
pub fn enabled(block: Option<&ConfigValue>) -> bool {
    let Some(ConfigValue::Object(fields)) = block else {
        return false;
    };
    // load_config swaps an os.environ/NAME value before this gate, so the block reader resolves it
    match fields.get(ENABLED_SETTING) {
        Some(ConfigValue::Bool(enabled)) => *enabled,
        Some(ConfigValue::Text(text)) => text.starts_with(ENVIRONMENT_PREFIX),
        Some(
            ConfigValue::Null
            | ConfigValue::Number(_)
            | ConfigValue::List(_)
            | ConfigValue::Object(_),
        )
        | None => false,
    }
}
