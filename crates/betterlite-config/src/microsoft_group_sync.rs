use std::collections::BTreeMap;
use std::fmt::Display;

use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Deserialize;
use serde::de::Error as DeserializeError;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup, parse_view};
use crate::resolve::resolve_string;

mod tests;

pub const MICROSOFT_GRAPH_ENDPOINT_ENV: &str = "MICROSOFT_GRAPH_ENDPOINT";
pub const SERVICE_PRINCIPAL_ID_ENV: &str = "MICROSOFT_SERVICE_PRINCIPAL_ID";
pub const DEFAULT_GRAPH_API_BASE_URL: &str = "https://graph.microsoft.com/v1.0";
pub const TEAM_PARAMS_PATH: &str = "litellm_settings.default_team_params";

#[derive(Debug, Clone, Copy)]
enum Scalar {
    Money,
    Text,
    Whole,
}

// the scalar fields of litellm.default_team_params with a declared type to read an env string into
const TYPED_DEFAULTS: [(&str, Scalar); 5] = [
    ("budget_duration", Scalar::Text),
    ("max_budget", Scalar::Money),
    ("organization_id", Scalar::Text),
    ("rpm_limit", Scalar::Whole),
    ("tpm_limit", Scalar::Whole),
];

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
    // get_graph_api_base_url: get_secret_str(MICROSOFT_GRAPH_ENDPOINT) or the default, an empty secret included
    let mut endpoint = environment
        .lookup(MICROSOFT_GRAPH_ENDPOINT_ENV)
        .unwrap_or_default();
    if endpoint.is_empty() {
        DEFAULT_GRAPH_API_BASE_URL.clone_into(&mut endpoint);
    }
    let service_principal_id = environment
        .lookup(SERVICE_PRINCIPAL_ID_ENV)
        .filter(|value| !value.is_empty());
    let default_team_params = raw
        .litellm_settings
        .default_team_params
        .map(|value| team_params(value, environment))
        .transpose()?;
    Ok(Settings {
        graph_api_base_url: endpoint,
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
    let mut references = Vec::new();
    for (key, scalar) in TYPED_DEFAULTS {
        let Some(JsonData::String(reference)) = fields.get(key) else {
            continue;
        };
        if let Some(variable) = reference.strip_prefix("os.environ/") {
            references.push((key, scalar, variable.to_owned()));
        }
    }
    let mut resolved = resolve_object(fields, TEAM_PARAMS_PATH, lookup)?;
    read_typed_defaults(&mut resolved, &references)?;
    Ok(resolved)
}

// pydantic coerces the resolved env text into the field's type in LiteLLM; docs/compatibility.md parses it instead, empty as unset
fn read_typed_defaults(
    fields: &mut BTreeMap<String, JsonData>,
    references: &[(&'static str, Scalar, String)],
) -> Result<(), ConfigError> {
    for (key, scalar, variable) in references {
        let Some(JsonData::String(text)) = fields.get(*key) else {
            continue;
        };
        let resolved = match *scalar {
            Scalar::Money => betterlite_env::number::<Decimal>(variable, text)?
                .and_then(|amount| amount.to_f64())
                .and_then(Number::from_f64)
                .map(JsonData::Number),
            Scalar::Text => (!text.is_empty()).then_some(JsonData::String(text.clone())),
            Scalar::Whole => betterlite_env::number::<i64>(variable, text)?
                .map(|limit| JsonData::Number(Number::from(limit))),
        };
        if let Some(value) = resolved {
            fields.insert((*key).to_owned(), value);
        } else {
            fields.remove(*key);
        }
    }
    Ok(())
}

// proxy_server.py resolves os.environ/ in mapping values and in mappings inside lists; strings under a plain list stay text
fn resolve_field(
    value: JsonData,
    path: &str,
    lookup: &dyn EnvironmentLookup,
) -> Result<JsonData, ConfigError> {
    match value {
        JsonData::String(text) => resolve_string(text, path, lookup).map(JsonData::String),
        JsonData::Array(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            for item in items {
                let kept = match item {
                    JsonData::Object(fields) => {
                        JsonData::Object(resolve_object(fields, path, lookup)?)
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
        JsonData::Object(fields) => Ok(JsonData::Object(resolve_object(fields, path, lookup)?)),
        other @ (JsonData::Null | JsonData::Bool(_) | JsonData::Number(_)) => Ok(other),
    }
}

fn resolve_object(
    fields: BTreeMap<String, JsonData>,
    path: &str,
    lookup: &dyn EnvironmentLookup,
) -> Result<BTreeMap<String, JsonData>, ConfigError> {
    let mut resolved = BTreeMap::new();
    for (key, field) in fields {
        let child = format!("{path}.{key}");
        let kept = resolve_field(field, &child, lookup)?;
        resolved.insert(key, kept);
    }
    Ok(resolved)
}

fn invalid<M>(path: &str, message: M) -> ConfigError
where
    M: Display,
{
    ConfigError::Yaml {
        source: <serde_saphyr::Error as DeserializeError>::custom(format!("{path}: {message}")),
    }
}
