use std::collections::BTreeMap;
use std::fmt::Display;

use betterlite_db::budget_permission_rows::JsonData;
use serde::Deserialize;
use serde::de::Error as DeserializeError;

use crate::loader::{ConfigError, EnvironmentLookup, parse_view};
use crate::resolve::resolve_string;

mod tests;

pub const MICROSOFT_GRAPH_ENDPOINT_ENV: &str = "MICROSOFT_GRAPH_ENDPOINT";
// ast-grep-ignore: no-long-names - the environment variable's name
pub const MICROSOFT_SERVICE_PRINCIPAL_ID_ENV: &str = "MICROSOFT_SERVICE_PRINCIPAL_ID";
pub const DEFAULT_GRAPH_API_BASE_URL: &str = "https://graph.microsoft.com/v1.0";
pub const TEAM_PARAMS_PATH: &str = "litellm_settings.default_team_params";

// how deep an os.environ/ reference inside default_team_params may nest, as auth_user_lookup bounds its values
const MAX_NESTED_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub graph_api_base_url: String,
    pub service_principal_id: Option<String>,
    pub default_team_params: Option<BTreeMap<String, JsonData>>,
}

#[derive(Debug, thiserror::Error)]
pub enum GraphSettingsError {
    #[error(transparent)]
    Config(#[from] ConfigError),
}

// get_graph_api_base_url: get_secret_str(MICROSOFT_GRAPH_ENDPOINT) or the default, an empty secret included
#[must_use]
pub fn graph_api_base_url(configured: Option<&str>) -> &str {
    match configured.filter(|value| !value.is_empty()) {
        Some(value) => value,
        None => DEFAULT_GRAPH_API_BASE_URL,
    }
}

#[derive(Debug, Default, Deserialize)]
struct Raw {
    #[serde(default)]
    litellm_settings: RawLiteLlm,
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlm {
    default_team_params: Option<JsonData>,
}

pub fn load_graph_settings<L>(source: &str, lookup: &L) -> Result<Settings, GraphSettingsError>
where
    L: EnvironmentLookup,
{
    let (raw, _unknown_keys) = parse_view::<Raw>(source)?;
    let environment: &dyn EnvironmentLookup = lookup;
    let configured_endpoint = environment.lookup(MICROSOFT_GRAPH_ENDPOINT_ENV);
    let endpoint = graph_api_base_url(configured_endpoint.as_deref());
    let service_principal_id = environment
        .lookup(MICROSOFT_SERVICE_PRINCIPAL_ID_ENV)
        .filter(|value| !value.is_empty());
    let default_team_params = raw
        .litellm_settings
        .default_team_params
        .map(|value| team_params(value, environment))
        .transpose()?;
    Ok(Settings {
        graph_api_base_url: endpoint.to_owned(),
        service_principal_id,
        default_team_params,
    })
}

fn team_params(
    value: JsonData,
    lookup: &dyn EnvironmentLookup,
) -> Result<BTreeMap<String, JsonData>, ConfigError> {
    let JsonData::Object(fields) = value else {
        return Err(invalid(TEAM_PARAMS_PATH, "the value must be a mapping"));
    };
    let mut resolved = BTreeMap::new();
    for (key, field) in fields {
        let path = format!("{TEAM_PARAMS_PATH}.{key}");
        resolved.insert(key, resolve_field(field, &path, lookup, 1)?);
    }
    Ok(resolved)
}

// proxy_server.py resolves os.environ/ in mapping values and in mappings inside lists; strings under a plain list stay text
fn resolve_field(
    value: JsonData,
    path: &str,
    lookup: &dyn EnvironmentLookup,
    depth: usize,
) -> Result<JsonData, ConfigError> {
    if depth > MAX_NESTED_DEPTH {
        return Err(invalid(
            path,
            "the value nests deeper than the supported limit",
        ));
    }
    match value {
        JsonData::String(text) => resolve_string(text, path, lookup).map(JsonData::String),
        JsonData::Array(items) => resolve_array(items, path, lookup, depth),
        JsonData::Object(fields) => resolve_object(fields, path, lookup, depth),
        other @ (JsonData::Null | JsonData::Bool(_) | JsonData::Number(_)) => Ok(other),
    }
}

fn resolve_array(
    items: Vec<JsonData>,
    path: &str,
    lookup: &dyn EnvironmentLookup,
    depth: usize,
) -> Result<JsonData, ConfigError> {
    let mut resolved = Vec::with_capacity(items.len());
    for item in items {
        let kept = match item {
            JsonData::Object(fields) => {
                resolve_object(fields, path, lookup, depth.saturating_add(1))?
            }
            other @ (JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::String(_)
            | JsonData::Array(_)) => other,
        };
        resolved.push(kept);
    }
    Ok(JsonData::Array(resolved))
}

fn resolve_object(
    fields: BTreeMap<String, JsonData>,
    path: &str,
    lookup: &dyn EnvironmentLookup,
    depth: usize,
) -> Result<JsonData, ConfigError> {
    let mut resolved = BTreeMap::new();
    for (key, field) in fields {
        let child = format!("{path}.{key}");
        resolved.insert(
            key,
            resolve_field(field, &child, lookup, depth.saturating_add(1))?,
        );
    }
    Ok(JsonData::Object(resolved))
}

fn invalid<M>(path: &str, message: M) -> ConfigError
where
    M: Display,
{
    ConfigError::Yaml {
        source: <serde_saphyr::Error as DeserializeError>::custom(format!("{path}: {message}")),
    }
}
