use std::collections::BTreeMap;
use std::env::home_dir;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use betterlite_config::loader::{ConfigError, ConfigLoader, EnvironmentLookup};
use betterlite_config::sections::chatgpt_token_store::home::HomeEnvironment;
use betterlite_config::sections::includes::{
    ConfigMap, IncludeError, LoadError, read_config, resolve_includes,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_redact::setting_redaction::dump_redacted_config;
use betterlite_redact::structured::Payload;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::python_hooks::PythonHooks;
use rust_decimal::Decimal;
use serde::Deserialize;

use super::error::LifespanError;

mod manager;
mod tests;

const CONFIG_FILE_PATH_VARIABLE: &str = "CONFIG_FILE_PATH";
pub(crate) const WORKER_CONFIG_VARIABLE: &str = "WORKER_CONFIG";
const CONFIG_BUCKET_VARIABLE: &str = "LITELLM_CONFIG_BUCKET_NAME";
const GENERAL_SETTINGS: &str = "general_settings";
const PLUGINS: &str = "plugins";
// initialize()'s signature default, applied only when the worker config omits the key
const DEFAULT_REQUEST_TIMEOUT: f64 = 600.0;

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
    pub request_timeout: CliTimeout,
    pub max_budget: Option<Decimal>,
    pub drop_params: Option<bool>,
    pub add_function_to_prompt: Option<bool>,
    pub headers: Option<BTreeMap<String, String>>,
    pub use_queue: Option<bool>,
    pub save: Option<bool>,
    pub config: Option<String>,
}

// the CLI writes null for an absent --request_timeout, which sets no timeout; only a missing key gets the 600
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(transparent)]
pub struct CliTimeout(pub Option<f64>);

impl Default for CliTimeout {
    fn default() -> Self {
        Self(Some(DEFAULT_REQUEST_TIMEOUT))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConfigSource {
    ConfigFile(String),
    WorkerFile(String),
    Bucket,
    WorkerObject(Box<CliValues>),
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

struct FoldedEnvironment(HomeEnvironment);

impl EnvironmentLookup for FoldedEnvironment {
    fn lookup(&self, name: &str) -> Option<String> {
        let folded = if cfg!(windows) {
            name.to_uppercase()
        } else {
            String::from(name)
        };
        self.0.lookup(&folded)
    }

    fn system_home(&self) -> Option<PathBuf> {
        self.0.system_home()
    }
}

pub async fn load(
    path: &str,
    environment: &BTreeMap<String, String>,
    secrets: &SecretLookup,
    python_hooks: &Arc<PythonHooks>,
) -> Result<Config, LifespanError> {
    let location = Path::new(path);
    let resolved = read_config(location)
        .and_then(|config| resolve_includes(config, location))
        .map_err(|source| LoadError::Includes { source })
        .map_err(|source| config_file_error(path, location, source))?;
    let prepared = manager::prepare(resolved, location, environment, secrets, python_hooks).await?;
    let manager::PreparedLoad {
        config: mut resolved_config,
        environment: loader_environment,
    } = prepared;
    let had_plugins = strip_plugins(&mut resolved_config);
    let source_text = serde_json::to_string(&resolved_config)
        .map_err(|source| LoadError::Serialize { source })
        .map_err(|source| config_file_error(path, location, source))?;
    let loader = ConfigLoader {
        lookup: FoldedEnvironment(HomeEnvironment {
            variables: loader_environment,
            home: home_dir(),
        }),
    };
    let mut parsed = loader
        .load(&source_text)
        .map_err(|source| config_file_error(path, location, LoadError::Config { source }))?;
    // Master-key selection needs a populated section even when its only value was stripped.
    let general = &mut parsed.document.general_settings;
    if had_plugins && general.is_empty() {
        general.insert(PLUGINS.to_owned(), ConfigValue::Null);
    }
    Ok(parsed)
}

// general_settings.plugins belongs to startup's file state, which load_config reads after resolving its references
fn strip_plugins(config: &mut ConfigMap) -> bool {
    config
        .get_mut(GENERAL_SETTINGS)
        .and_then(JsonValue::as_object_mut)
        .and_then(|general| general.remove(PLUGINS))
        .is_some()
}

fn config_file_error(path: &str, location: &Path, source: LoadError) -> LifespanError {
    log_load_error(&source, location);
    LifespanError::ConfigFile {
        path: path.to_owned(),
        source: Box::new(source),
    }
}

fn log_load_error(error: &LoadError, location: &Path) {
    match error {
        LoadError::Config { source } => log_config_error(source, location),
        LoadError::Includes { source } => log_include_error(source, location),
        LoadError::Serialize { source } => {
            tracing::error!(
                path = %location.display(),
                error = %source,
                "failed to serialize resolved configuration"
            );
        }
    }
}

fn log_config_error(error: &ConfigError, location: &Path) {
    match error {
        ConfigError::Unsupported { paths } => {
            tracing::error!(
                category = "unsupported_key",
                paths = ?paths,
                location = %location.display(),
                "failed to load configuration"
            );
        }
        ConfigError::MissingEnvironment { variable, path } => {
            tracing::error!(
                category = "missing_environment",
                variable,
                path,
                location = %location.display(),
                "failed to load configuration"
            );
        }
        ConfigError::CustomDimensions(_)
        | ConfigError::Yaml { .. }
        | ConfigError::InvalidFloat { .. }
        | ConfigError::InvalidInteger { .. }
        | ConfigError::InvalidScalar { .. }
        | ConfigError::Environment { .. }
        | ConfigError::LoadThread { .. } => {
            tracing::error!(
                category = error.category(),
                location = %location.display(),
                "failed to load configuration"
            );
        }
    }
}

fn log_include_error(error: &IncludeError, location: &Path) {
    if let IncludeError::Yaml { path, .. } = error {
        tracing::error!(category = "yaml", include = %path.display(), location = %location.display(), "failed to read or resolve configuration");
    } else {
        tracing::error!(path = %location.display(), error = %error, "failed to read or resolve configuration");
    }
}

#[must_use]
pub fn redact_worker_config(raw: Option<&str>) -> Option<String> {
    let text = raw?;
    match serde_json::from_str::<Payload>(text) {
        Ok(payload @ Payload::Object(_)) => {
            Some(dump_redacted_config(Some(&payload), false).unwrap_or_else(|| text.to_owned()))
        }
        Ok(
            Payload::Null
            | Payload::Bool(_)
            | Payload::Number(_)
            | Payload::String(_)
            | Payload::Array(_),
        )
        | Err(_) => Some(text.to_owned()),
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
    Ok(ConfigSource::WorkerObject(Box::new(values)))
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
