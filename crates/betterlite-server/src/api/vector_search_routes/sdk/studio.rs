use std::collections::BTreeMap;

use betterlite_config::sections::studio_identity::{DEFAULT_API_BASE, Settings};
use betterlite_config::types::Config;
use secrecy::{ExposeSecret, SecretString};

pub(in crate::api::vector_search_routes) fn settings(
    config: &Config,
    startup: &BTreeMap<String, String>,
) -> Settings {
    let mut resolved = config.sections.studio_identity.clone();
    let configured = &config.environment_variables;
    if let Some(base) = configured.get("GEMINI_API_BASE") {
        base.as_ref()
            .map(ExposeSecret::expose_secret)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_API_BASE)
            .clone_into(&mut resolved.api_base);
    }
    // A YAML override replaces only its own variable, before Google's key takes precedence.
    let keys = ["GOOGLE_API_KEY", "GEMINI_API_KEY"];
    if keys.iter().any(|name| configured.contains_key(*name)) {
        resolved.environment_key = keys.into_iter().find_map(|name| {
            let key = match configured.get(name) {
                Some(value) => value.clone(),
                None => startup
                    .get(name)
                    .map(|value| SecretString::from(value.as_str())),
            };
            key.filter(|value| !value.expose_secret().is_empty())
        });
    }
    resolved
}
