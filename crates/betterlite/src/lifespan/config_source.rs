use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::includes::load_file;
use betterlite_config::types::Config;
use betterlite_redact::setting_redaction::dump_redacted_config;
use betterlite_redact::structured::Payload;
use rust_decimal::Decimal;
use serde::Deserialize;

use super::error::LifespanError;

const CONFIG_FILE_PATH_VARIABLE: &str = "CONFIG_FILE_PATH";
const WORKER_CONFIG_VARIABLE: &str = "WORKER_CONFIG";
const CONFIG_BUCKET_VARIABLE: &str = "LITELLM_CONFIG_BUCKET_NAME";

// initialize()'s signature defaults, applied when the worker config omits a key
const DEFAULT_REQUEST_TIMEOUT: f64 = 600.0;
const DEFAULT_DROP_PARAMS: bool = true;
const DEFAULT_ADD_FUNCTION_TO_PROMPT: bool = true;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CliValues {
    pub model: Option<String>,
    pub alias: Option<String>,
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub debug: Option<bool>,
    pub detailed_debug: Option<bool>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<i64>,
    pub request_timeout: Option<f64>,
    pub max_budget: Option<Decimal>,
    pub drop_params: Option<bool>,
    pub add_function_to_prompt: Option<bool>,
    pub headers: Option<BTreeMap<String, String>>,
    pub use_queue: Option<bool>,
    pub save: Option<bool>,
    pub config: Option<String>,
}

impl CliValues {
    #[must_use]
    pub fn request_timeout_or_default(&self) -> f64 {
        self.request_timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT)
    }

    #[must_use]
    pub fn drop_params_or_default(&self) -> bool {
        self.drop_params.unwrap_or(DEFAULT_DROP_PARAMS)
    }

    #[must_use]
    pub fn function_to_prompt_or_default(&self) -> bool {
        self.add_function_to_prompt
            .unwrap_or(DEFAULT_ADD_FUNCTION_TO_PROMPT)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConfigSource {
    ConfigFile(String),
    WorkerFile(String),
    Bucket,
    WorkerObject(CliValues),
    None,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigSourceError {
    #[error("WORKER_CONFIG is not valid JSON: {source}")]
    Json {
        #[source]
        source: serde_json::Error,
    },
    #[error("WORKER_CONFIG does not hold initialize() arguments: {source}")]
    Shape {
        #[source]
        source: serde_json::Error,
    },
}

pub fn resolve(environment: &BTreeMap<String, String>) -> Result<ConfigSource, ConfigSourceError> {
    let bucket = environment.contains_key(CONFIG_BUCKET_VARIABLE);
    if let Some(raw) = environment.get(CONFIG_FILE_PATH_VARIABLE) {
        if !is_yaml_file(raw) {
            return Ok(ConfigSource::None);
        }
        return Ok(if bucket {
            ConfigSource::Bucket
        } else {
            ConfigSource::ConfigFile(raw.clone())
        });
    }
    let Some(raw) = environment.get(WORKER_CONFIG_VARIABLE) else {
        return Ok(ConfigSource::None);
    };
    // with a bucket name set, any WORKER_CONFIG string is a config path for get_config's bucket branch
    if bucket {
        return Ok(ConfigSource::Bucket);
    }
    if is_yaml_file(raw) {
        return Ok(ConfigSource::WorkerFile(raw.clone()));
    }
    worker_object(raw)
}

pub(crate) fn worker_config(environment: &BTreeMap<String, String>) -> Option<&str> {
    environment.get(WORKER_CONFIG_VARIABLE).map(String::as_str)
}

pub fn load(path: &str, environment: &BTreeMap<String, String>) -> Result<Config, LifespanError> {
    let loader = ConfigLoader {
        lookup: environment.clone(),
    };
    load_file(&loader, path).map_err(|source| LifespanError::ConfigFile {
        path: path.to_owned(),
        source: Box::new(source),
    })
}

#[must_use]
pub fn redact_worker_config(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    match serde_json::from_str::<Payload>(raw) {
        Ok(payload @ Payload::Object(_)) => match dump_redacted_config(Some(&payload), false) {
            Some(redacted) => Some(redacted),
            None => Some(raw.to_owned()),
        },
        Ok(
            Payload::Null
            | Payload::Bool(_)
            | Payload::Number(_)
            | Payload::String(_)
            | Payload::Array(_),
        )
        | Err(_) => Some(raw.to_owned()),
    }
}

fn worker_object(raw: &str) -> Result<ConfigSource, ConfigSourceError> {
    let parsed: Payload =
        serde_json::from_str(raw).map_err(|source| ConfigSourceError::Json { source })?;
    let Payload::Object(mut fields) = parsed else {
        return Ok(ConfigSource::None);
    };
    drop(fields.remove("telemetry"));
    let values = serde_json::from_value(Payload::Object(fields))
        .map_err(|source| ConfigSourceError::Shape { source })?;
    Ok(ConfigSource::WorkerObject(values))
}

fn is_yaml_file(raw: &str) -> bool {
    let path = Path::new(raw);
    path.is_file()
        && path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("yaml") || extension.eq_ignore_ascii_case("yml")
            })
}
