use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::text_to_bool;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup, parse_view};
use crate::resolve::resolve_string;
use crate::sections::Section;
use crate::types::LoadedDocument;

mod tests;

const IGNORE_PATH: &str = "router_settings.ignore_invalid_deployments";

#[derive(Deserialize)]
struct RawRow {
    #[serde(default)]
    litellm_params: ConfigObject,
}

#[derive(Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawRow>,
    #[serde(default)]
    router_settings: RawRouter,
}

#[derive(Debug, Default, Deserialize)]
struct RawRouter {
    #[serde(default)]
    ignore_invalid_deployments: Option<RawFlag>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Boolean(bool),
    Text(String),
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    // skip a deployment that fails to build instead of failing the whole model list
    pub ignore_invalid_deployments: bool,
    references: BTreeMap<String, SecretString>,
    pub generated_ids: OnceLock<Vec<Option<String>>>,
}

impl Section for Raw {
    type Settings = Settings;

    fn parse(source: &str) -> Result<(Self, BTreeSet<String>), ConfigError> {
        let (raw, mut ignored) = parse_view::<Self>(source)?;
        // Reading the parameters for identity must leave validation of their keys to the typed sections.
        ignored.insert("model_list".to_owned());
        Ok((raw, ignored))
    }

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let ignore_invalid_deployments = match self.router_settings.ignore_invalid_deployments {
            None => false,
            Some(RawFlag::Boolean(flag)) => flag,
            Some(RawFlag::Text(text)) => {
                let name = text
                    .strip_prefix("os.environ/")
                    .unwrap_or(IGNORE_PATH)
                    .to_owned();
                let resolved = resolve_string(text, IGNORE_PATH, lookup)?;
                betterlite_env::flag(&name, &resolved)?.unwrap_or(false)
            }
        };
        let mut references = BTreeMap::new();
        for row in &self.model_list {
            for field in row.litellm_params.values() {
                capture(field, lookup, &mut references);
            }
        }
        Ok(Settings {
            ignore_invalid_deployments,
            references,
            generated_ids: OnceLock::new(),
        })
    }
}

// Capture the text before YAML exports and before numeric conversion or top-level limit overrides.
fn capture(
    value: &ConfigValue,
    lookup: &dyn EnvironmentLookup,
    references: &mut BTreeMap<String, SecretString>,
) {
    match value {
        ConfigValue::Text(text) => {
            if let Some(name) = text.strip_prefix("os.environ/")
                && let Some(raw) = lookup.lookup(name)
            {
                references.insert(name.to_owned(), SecretString::from(raw));
            }
        }
        ConfigValue::Object(fields) => {
            for item in fields.values() {
                capture(item, lookup, references);
            }
        }
        ConfigValue::List(items) => {
            for item in items {
                capture(item, lookup, references);
            }
        }
        ConfigValue::Null | ConfigValue::Bool(_) | ConfigValue::Number(_) => {}
    }
}

impl Settings {
    #[must_use]
    pub fn loaded_params(&self, document: &LoadedDocument, index: usize) -> Option<JsonObject> {
        let ConfigValue::List(entries) = document.values.get("model_list")? else {
            return None;
        };
        let ConfigValue::Object(entry) = entries.get(index)? else {
            return None;
        };
        let ConfigValue::Object(fields) = entry.get("litellm_params")? else {
            return None;
        };
        Some(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), self.resolved(value, true)))
                .collect(),
        )
    }

    fn resolved(&self, value: &ConfigValue, mapping: bool) -> Json {
        match value {
            ConfigValue::Null => Json::Null,
            ConfigValue::Bool(flag) => Json::Bool(*flag),
            ConfigValue::Number(number) => Json::Number(number.clone()),
            ConfigValue::Text(text) => {
                let Some(name) = text.strip_prefix("os.environ/").filter(|_| mapping) else {
                    return Json::Text(text.clone());
                };
                let Some(raw) = self.references.get(name).map(ExposeSecret::expose_secret) else {
                    return Json::Null;
                };
                text_to_bool(raw).map_or_else(|| Json::Text(raw.to_owned()), Json::Bool)
            }
            ConfigValue::Object(fields) => Json::Object(
                fields
                    .iter()
                    .map(|(key, item)| (key.clone(), self.resolved(item, mapping)))
                    .collect(),
            ),
            // Only objects directly in a list have their references resolved by router_boot.
            ConfigValue::List(items) => Json::List(
                items
                    .iter()
                    .map(|item| {
                        self.resolved(item, mapping && matches!(item, ConfigValue::Object(_)))
                    })
                    .collect(),
            ),
        }
    }
}
