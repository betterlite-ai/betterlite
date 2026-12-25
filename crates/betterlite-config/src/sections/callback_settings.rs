use std::collections::BTreeMap;

use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::env_integer::get_env_int;
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;
use generic_api::{CALLBACK_TYPE, GenericApiEntry, Nested};

pub mod generic_api;
pub mod names;
mod tests;

const CAPACITY_VARIABLE: &str = "LITELLM_MAX_CALLBACKS";
const DEFAULT_CAPACITY: i64 = 100;
const OTEL_ENTRY: &str = "otel";
// hook_callback_args parses these entries' nested values, which LiteLLM hands to the hook constructors as they are
const HOOK_ENTRIES: [&str; 2] = ["lakera_prompt_injection", "presidio"];
// the nested callback_settings.otel keys RawOtel declares, including its aliases; otel_settings parses them
const OTEL_NESTED_KEYS: [&str; 12] = [
    "LITELLM_OTEL_BAGGAGE_METADATA_KEYS",
    "LITELLM_OTEL_BAGGAGE_PROMOTED_KEYS",
    "LITELLM_OTEL_BAGGAGE_TEAM_METADATA_KEYS",
    "LITELLM_OTEL_EXCLUDED_SERVICES",
    "attributes",
    "baggage_metadata_keys",
    "baggage_promoted_keys",
    "baggage_team_metadata_keys",
    "excluded_services",
    "exporters",
    "mapper_names",
    "resource_attributes",
];

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    callback_settings: BTreeMap<String, IndexMap<String, RawValue>>,
    #[serde(default)]
    litellm_settings: RawLiteLlm,
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlm {
    #[serde(default)]
    callbacks: Option<RawCallbackList>,
    #[serde(default)]
    success_callback: Vec<String>,
    #[serde(default)]
    failure_callback: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawCallbackList {
    One(String),
    Many(Vec<String>),
}

impl RawCallbackList {
    fn names(&self) -> Vec<&str> {
        match self {
            Self::One(name) => vec![name.as_str()],
            Self::Many(names) => names.iter().map(String::as_str).collect(),
        }
    }

    fn into_names(self) -> Vec<String> {
        match self {
            Self::One(name) => vec![name],
            Self::Many(names) => names,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawValue {
    Text(String),
    Number(serde_json::Number),
    Flag(bool),
    Null,
    Strings(Vec<String>),
    Table(IndexMap<String, String>),
    Other(IgnoredAny),
}

impl RawValue {
    fn into_callback_value<L>(
        self,
        path: &str,
        lookup: &L,
    ) -> Result<Option<CallbackValue>, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(match self {
            Self::Text(text) => Some(CallbackValue::Text(SecretString::from(resolve_string(
                text, path, lookup,
            )?))),
            Self::Number(number) => Some(CallbackValue::Number(number.to_string())),
            Self::Flag(set) => Some(CallbackValue::Flag(set)),
            Self::Null => Some(CallbackValue::Null),
            Self::Strings(_) | Self::Table(_) | Self::Other(_) => None,
        })
    }
}

#[derive(Clone, Debug)]
enum CallbackValue {
    Flag(bool),
    Null,
    Number(String),
    Text(SecretString),
}

impl CallbackValue {
    fn exposed_text(&self) -> Option<String> {
        match self {
            Self::Text(secret) => Some(secret.expose_secret().to_owned()),
            Self::Number(number) => Some(number.clone()),
            Self::Flag(set) => Some(if *set { "True" } else { "False" }.to_owned()),
            Self::Null => None,
        }
    }
}

// every value stays a secret until the adapter or validator that reads it exposes it
#[derive(Clone, Debug, Default)]
pub struct CallbackEntry {
    values: IndexMap<String, CallbackValue>,
    generic_api: Option<GenericApiEntry>,
}

impl CallbackEntry {
    #[must_use]
    pub fn exposed_variables(&self) -> IndexMap<String, String> {
        self.values
            .iter()
            .filter_map(|(key, value)| value.exposed_text().map(|text| (key.clone(), text)))
            .collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub callbacks: Vec<String>,
    pub success_callback: Vec<String>,
    pub failure_callback: Vec<String>,
    pub callback_settings: BTreeMap<String, CallbackEntry>,
    pub max_callbacks: usize,
}

impl Settings {
    // the entries whose callback_type is generic_api, by callback name
    #[must_use]
    pub fn generic_api_entries(&self) -> BTreeMap<String, GenericApiEntry> {
        self.callback_settings
            .iter()
            .filter_map(|(name, entry)| Some((name.clone(), entry.generic_api.clone()?)))
            .collect()
    }
}

// LiteLLM's _add_custom_callback_generic_api_str turns a name its generic_api entry declares into a logger in every list
fn unavailable_paths(lists: &RawLiteLlm, entries: &BTreeMap<String, CallbackEntry>) -> Vec<String> {
    let unknown = |name: &str| {
        names::CallbackName::from_name(name).is_none()
            && entries
                .get(name)
                .is_none_or(|entry| entry.generic_api.is_none())
    };
    let mut paths = Vec::new();
    let callbacks = lists
        .callbacks
        .as_ref()
        .map(RawCallbackList::names)
        .unwrap_or_default();
    // LiteLLM's non-list branch hands the value to get_instance_fn without checking the known list
    let scalar_callback = matches!(&lists.callbacks, Some(RawCallbackList::One(_)));
    if scalar_callback
        || callbacks
            .iter()
            .any(|name| !names::CALLBACKS_ONLY.contains(name) && unknown(name))
    {
        paths.push("litellm_settings.callbacks".to_owned());
    }
    for (path, names) in [
        ("litellm_settings.success_callback", &lists.success_callback),
        ("litellm_settings.failure_callback", &lists.failure_callback),
    ] {
        if names.iter().any(|name| unknown(name)) {
            paths.push(path.to_owned());
        }
    }
    paths
}

// LiteLLM resolves every os.environ reference in the config before it reads callback_type
fn declares_generic_api<L>(
    name: &str,
    values: &IndexMap<String, RawValue>,
    lookup: &L,
) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(RawValue::Text(kind)) = values.get("callback_type") else {
        return Ok(false);
    };
    let path = format!("callback_settings.{name}.callback_type");
    Ok(resolve_string(kind.clone(), &path, lookup)? == CALLBACK_TYPE)
}

fn callback_entry<L>(
    name: &str,
    values: IndexMap<String, RawValue>,
    paths: &mut Vec<String>,
    lookup: &L,
) -> Result<CallbackEntry, ConfigError>
where
    L: EnvironmentLookup,
{
    let generic = declares_generic_api(name, &values, lookup)?;
    let mut nested = Nested::default();
    let mut converted = IndexMap::new();
    for (key, value) in values {
        let path = format!("callback_settings.{name}.{key}");
        let remaining = if generic {
            nested.take(&key, value, &path, lookup)?
        } else {
            Some(value)
        };
        let Some(unclaimed) = remaining else {
            continue;
        };
        if let Some(setting) = unclaimed.into_callback_value(&path, lookup)? {
            converted.insert(key, setting);
            continue;
        }
        let owned = (name == OTEL_ENTRY && OTEL_NESTED_KEYS.contains(&key.as_str()))
            || HOOK_ENTRIES.contains(&name);
        if !owned {
            paths.push(path);
        }
    }
    let generic_api = generic
        .then(|| generic_api::entry(nested, &converted, name))
        .transpose()?;
    Ok(CallbackEntry {
        values: converted,
        generic_api,
    })
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let raw_capacity = get_env_int(
            lookup.lookup(CAPACITY_VARIABLE).as_deref(),
            DEFAULT_CAPACITY,
        );
        // a negative or oversized limit admits nothing, exactly as LiteLLM's negative limit skips every add
        let max_callbacks = usize::try_from(raw_capacity).unwrap_or_default();
        let mut entry_paths = Vec::new();
        let mut callback_settings = BTreeMap::new();
        for (name, values) in self.callback_settings {
            let entry = callback_entry(&name, values, &mut entry_paths, lookup)?;
            callback_settings.insert(name, entry);
        }
        let mut paths = unavailable_paths(&self.litellm_settings, &callback_settings);
        paths.extend(entry_paths);
        if !paths.is_empty() {
            return Err(ConfigError::Unsupported { paths });
        }
        Ok(Settings {
            callbacks: self
                .litellm_settings
                .callbacks
                .map(RawCallbackList::into_names)
                .unwrap_or_default(),
            success_callback: self.litellm_settings.success_callback,
            failure_callback: self.litellm_settings.failure_callback,
            callback_settings,
            max_callbacks,
        })
    }
}
