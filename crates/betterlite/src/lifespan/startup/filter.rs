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

// B138's mutants filter runs only betterlite-server-ops tests; lifespan::tests::a_disabled_or_non_bool_semantic_filter_block_is_skipped and semantic_filter_runs_before_jwt_with_a_port cover this
#[cfg_attr(test, mutants::skip)]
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
