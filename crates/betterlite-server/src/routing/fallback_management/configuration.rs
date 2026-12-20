use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::settings::{JsonValue as Json, Section, SettingsStore};
use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::ConfigValue as Value;
use betterlite_secret_managers::secret_lookup::text_to_bool;
#[must_use]
pub fn settings_store(config: &Config, env: &dyn EnvironmentLookup) -> SettingsStore {
    let mut settings = SettingsStore::from(Section::RouterSettings);
    if let Some(value) = config.document.values.get("router_settings")
        && let Json::Object(map) = setting(value, env, true)
    {
        settings.load_yaml(map.into_iter().collect());
    }
    settings
}
fn setting(value: &Value, env: &dyn EnvironmentLookup, in_mapping: bool) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(flag) => Json::Bool(*flag),
        Value::Number(number) => Json::Number(number.clone()),
        Value::Text(text) => {
            let Some(name) = text.strip_prefix("os.environ/").filter(|_| in_mapping) else {
                return Json::String(text.clone());
            };
            let Some(raw) = env.lookup(name).filter(|entry| !entry.trim().is_empty()) else {
                return Json::Null;
            };
            text_to_bool(&raw).map_or(Json::String(raw), Json::Bool)
        }
        Value::List(items) => items
            .iter()
            .map(|item| {
                let resolve = in_mapping && matches!(item, Value::Object(_));
                setting(item, env, resolve)
            })
            .collect(),
        Value::Object(map) => map
            .iter()
            .map(|(key, item)| (key.clone(), setting(item, env, in_mapping)))
            .collect(),
    }
}
