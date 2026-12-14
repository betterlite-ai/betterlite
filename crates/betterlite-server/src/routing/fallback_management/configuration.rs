use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::ConfigValue as Value;
#[must_use]
pub fn settings_store(config: &Config) -> SettingsStore {
    let mut settings = SettingsStore::from(Section::RouterSettings);
    if let Some(Value::Object(map)) = config.document.values.get("router_settings") {
        let pairs = map.iter().map(|(name, item)| (name.clone(), setting(item)));
        settings.load_yaml(pairs.collect());
    }
    settings
}
fn setting(value: &Value) -> JsonValue {
    match value {
        Value::Null => JsonValue::Null,
        Value::Bool(flag) => JsonValue::Bool(*flag),
        Value::Number(number) => JsonValue::Number(number.clone()),
        Value::Text(text) => JsonValue::String(text.clone()),
        Value::List(items) => JsonValue::Array(items.iter().map(setting).collect()),
        Value::Object(map) => {
            let pairs = map.iter().map(|(name, item)| (name.clone(), setting(item)));
            JsonValue::Object(pairs.collect())
        }
    }
}
