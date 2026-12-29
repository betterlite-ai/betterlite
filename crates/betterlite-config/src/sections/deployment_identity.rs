use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::text_to_bool;
use secrecy::{ExposeSecret, SecretString};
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
    pub ignore_invalid_deployments: bool,
    pub inputs: Arc<Inputs>,
}

pub type GeneratedIds = Arc<[Option<String>]>;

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
        let mut inputs = Inputs::default();
        for row in &self.model_list {
            for field in row.litellm_params.values() {
                capture(field, lookup, &mut inputs.env);
            }
        }

        Ok(Settings {
            ignore_invalid_deployments,
            inputs: Arc::new(inputs),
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
                let Some(raw) = self.inputs.env.get(name).map(ExposeSecret::expose_secret) else {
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

    #[must_use]
    pub fn cached_ids<Build>(&self, build: Build) -> GeneratedIds
    where
        Build: FnOnce() -> GeneratedIds,
    {
        let mut ids = self
            .inputs
            .generated_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(ids.get_or_insert_with(build))
    }
}

// Startup and router assembly can read different clones of the same loaded configuration.
#[derive(Debug, Default)]
pub struct Inputs {
    env: BTreeMap<String, SecretString>,
    generated_ids: Mutex<Option<GeneratedIds>>,
}
