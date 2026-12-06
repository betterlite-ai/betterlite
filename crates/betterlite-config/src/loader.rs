use betterlite_models::call_helpers::drop_params::drop_params_env_flag;
use betterlite_reporting::safe_proxy_config::ConfigObject;
use secrecy::SecretString;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::num::{ParseFloatError, ParseIntError};
use std::panic;
use std::path::PathBuf;
use std::thread;
use thiserror::Error;
use tracing::Span;
use tracing::dispatcher::{get_default, set_default};

use crate::providers::bedrock::request_policy::metadata_fields;
use crate::providers::vertex::gemini_live_defer_setup;
use crate::raw::{RawConfig, RawGeneral, RawLiteLlm, RawNumber, RawRouter};
use crate::resolve::{parse_float, parse_integer, resolve_number as number, resolve_secret};
use crate::secret_codec::general_settings;
use crate::sections::custom_dimensions::LoadError;
use crate::sections::{RawSections, Sections};
use crate::types::{
    Config, GeneralSettings, LiteLlmSettings, LoadedDocument, ProxyTrust, RouterSettings,
};
mod deployment;
pub mod startup;
use deployment::convert_deployment;
pub trait EnvironmentLookup: Send + Sync {
    fn lookup(&self, name: &str) -> Option<String>;
    fn system_home(&self) -> Option<PathBuf> {
        None
    }
}
impl EnvironmentLookup for BTreeMap<String, String> {
    fn lookup(&self, name: &str) -> Option<String> {
        self.get(name).cloned()
    }
}
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error(transparent)]
    CustomDimensions(#[from] LoadError),
    #[error(transparent)]
    Environment {
        #[from]
        source: betterlite_env::EnvError,
    },
    #[error("invalid YAML: {source}")]
    Yaml {
        #[source]
        source: serde_saphyr::Error,
    },
    #[error("unsupported config keys: {paths:?}")]
    Unsupported { paths: Vec<String> },
    #[error("environment variable {variable} for {path} is not set")]
    MissingEnvironment { variable: String, path: String },
    #[error("invalid number at {path}: {source}")]
    InvalidFloat {
        path: String,
        #[source]
        source: ParseFloatError,
    },
    #[error("invalid integer at {path}: {source}")]
    InvalidInteger {
        path: String,
        #[source]
        source: ParseIntError,
    },
    #[error("invalid scalar at {path}")]
    InvalidScalar { path: String, value: bool },
    #[error("could not start the config load thread: {source}")]
    LoadThread {
        #[source]
        source: io::Error,
    },
}

impl ConfigError {
    #[must_use]
    pub const fn category(&self) -> &'static str {
        match self {
            Self::CustomDimensions(_) => "custom_dimensions",
            Self::Yaml { .. } => "yaml",
            Self::Unsupported { .. } => "unsupported_key",
            Self::MissingEnvironment { .. } => "missing_environment",
            Self::InvalidFloat { .. } => "invalid_float",
            Self::InvalidInteger { .. } => "invalid_integer",
            Self::InvalidScalar { .. } => "invalid_scalar",
            Self::Environment { .. } => "environment",
            Self::LoadThread { .. } => "load_thread",
        }
    }
}

pub struct ConfigLoader<L> {
    pub lookup: L,
}

// the loader walks deep YAML once per section, so its thread gets a stack sized for the walk
const CONFIG_LOAD_STACK_SIZE: usize = 64 * 1024 * 1024;

impl<L: EnvironmentLookup + Sync> ConfigLoader<L> {
    pub fn load(&self, source: &str) -> Result<Config, ConfigError> {
        // scoped subscribers and spans live on the caller's thread, so the load thread re-enters them
        let dispatch = get_default(Clone::clone);
        let span = Span::current();
        thread::scope(|scope| {
            let handle = thread::Builder::new()
                .name("config-load".to_owned())
                .stack_size(CONFIG_LOAD_STACK_SIZE)
                .spawn_scoped(scope, || {
                    let _dispatch = set_default(&dispatch);
                    span.in_scope(|| self.load_document(source))
                })
                .map_err(|error| ConfigError::LoadThread { source: error })?;
            match handle.join() {
                Ok(result) => result,
                Err(payload) => panic::resume_unwind(payload),
            }
        })
    }

    fn load_document(&self, source: &str) -> Result<Config, ConfigError> {
        let (raw, core_ignored) = parse_view::<RawConfig>(source)?;
        let mut ignored = vec![core_ignored];
        let raw_sections = RawSections::parse(source, &mut ignored)?;
        let paths = unknown_paths(&ignored);
        if !paths.is_empty() {
            return Err(ConfigError::Unsupported { paths });
        }
        // LiteLLM's env fallback warns and turns the flag on, unlike the request-level flag which warns and off
        let drop_params =
            drop_params_env_flag(self.lookup.lookup("LITELLM_DROP_PARAMS").as_deref());
        if drop_params.warned {
            tracing::warn!("LITELLM_DROP_PARAMS is not a flag value, treating it as on");
        }
        let sections = raw_sections.convert(&DropParamsLookup {
            lookup: &self.lookup,
            enabled: drop_params.enabled,
        })?;
        // a copy of the document for the proxy bug report; parsing it after the unknown-key check keeps that check unchanged
        let document = document_copy(source)?;
        convert(raw, sections, &self.lookup, document)
    }
}

pub fn parse_view<View>(source: &str) -> Result<(View, BTreeSet<String>), ConfigError>
where
    View: DeserializeOwned,
{
    let mut ignored = BTreeSet::new();
    let value = serde_saphyr::with_deserializer_from_str(source, |deserializer| {
        serde_ignored::deserialize(deserializer, |path| {
            ignored.insert(path.to_string());
        })
    })
    .map_err(|yaml_error| ConfigError::Yaml { source: yaml_error })?;
    Ok((value, ignored))
}

// the bug report reads general_settings as plain data, and the typed view lifts it out of the document map
#[derive(Default, Deserialize)]
struct DocumentView {
    #[serde(default)]
    general_settings: ConfigObject,
}

fn document_copy(source: &str) -> Result<LoadedDocument, ConfigError> {
    let values = serde_saphyr::from_str::<Option<ConfigObject>>(source)
        .map_err(|yaml_error| ConfigError::Yaml { source: yaml_error })?
        .unwrap_or_default();
    let view = serde_saphyr::from_str::<Option<DocumentView>>(source)
        .map_err(|yaml_error| ConfigError::Yaml { source: yaml_error })?
        .unwrap_or_default();
    Ok(LoadedDocument {
        values,
        general_settings: view.general_settings,
    })
}

// a key is unknown when every view ignored it or one of its parents; only the outermost such paths are reported
pub(crate) fn unknown_paths(views: &[BTreeSet<String>]) -> Vec<String> {
    let mut unknown = BTreeSet::new();
    for path in views.iter().flatten() {
        let prefixes: Vec<&str> = path
            .match_indices('.')
            .map(|(index, _)| path.get(..index).unwrap_or(path))
            .chain([path.as_str()])
            .collect();
        if views
            .iter()
            .all(|view| prefixes.iter().any(|prefix| view.contains(*prefix)))
        {
            unknown.insert(path.as_str());
        }
    }
    unknown
        .iter()
        .filter(|path| {
            !unknown
                .iter()
                .any(|other| path.len() > other.len() && path.starts_with(&format!("{other}.")))
        })
        .map(|path| (*path).to_owned())
        .collect()
}
type Lookup<'lookup> = &'lookup dyn EnvironmentLookup;

// every section reads the env, drop-params resolved once by the loader, through this one type, so convert compiles once
struct DropParamsLookup<'lookup> {
    lookup: Lookup<'lookup>,
    enabled: bool,
}

impl EnvironmentLookup for DropParamsLookup<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        if name == "LITELLM_DROP_PARAMS" {
            return Some(self.enabled.to_string());
        }
        self.lookup.lookup(name)
    }

    fn system_home(&self) -> Option<PathBuf> {
        self.lookup.system_home()
    }
}

fn convert(
    raw: RawConfig,
    sections: Sections,
    lookup: Lookup<'_>,
    document: LoadedDocument,
) -> Result<Config, ConfigError> {
    let mut model_list = Vec::with_capacity(raw.model_list.len());
    for (index, deployment) in raw.model_list.into_iter().enumerate() {
        model_list.push(convert_deployment(deployment, index, lookup)?);
    }
    Ok(Config {
        model_list,
        general_settings: Box::new(convert_general(raw.general_settings, lookup)?),
        router_settings: Box::new(convert_router(raw.router_settings, lookup)?),
        litellm_settings: convert_litellm(raw.litellm_settings, lookup)?,
        environment_variables: convert_environment(raw.environment_variables, lookup)?,
        document: Box::new(document),
        sections: Box::new(sections),
    })
}
fn convert_general(raw: RawGeneral, lookup: Lookup<'_>) -> Result<GeneralSettings, ConfigError> {
    let master_key = resolve_secret(raw.master_key, "general_settings.master_key", lookup)?;
    Ok(general_settings(
        raw.encryption_algorithm,
        master_key,
        lookup,
    ))
}

fn convert_router(raw: RawRouter, lookup: Lookup<'_>) -> Result<RouterSettings, ConfigError> {
    let integer = |value: Option<RawNumber>, path: &str| number(value, path, lookup, parse_integer);
    let float = |value: Option<RawNumber>, path: &str| number(value, path, lookup, parse_float);
    let num_retries = integer(raw.num_retries, "router_settings.num_retries")?;
    let timeout = float(raw.timeout, "router_settings.timeout")?;
    let allowed_fails = integer(raw.allowed_fails, "router_settings.allowed_fails")?;
    let cooldown_time = float(raw.cooldown_time, "router_settings.cooldown_time")?;
    Ok(RouterSettings {
        routing_strategy: raw.routing_strategy,
        num_retries,
        timeout,
        allowed_fails,
        cooldown_time,
        fallbacks: raw.fallbacks,
    })
}

fn convert_litellm(raw: RawLiteLlm, lookup: Lookup<'_>) -> Result<LiteLlmSettings, ConfigError> {
    let retries_path = "litellm_settings.num_retries";
    let timeout_path = "litellm_settings.request_timeout";
    let num_retries = number(raw.num_retries, retries_path, lookup, parse_integer)?;
    let request_timeout = number(raw.request_timeout, timeout_path, lookup, parse_float)?;
    let (modify_params, default_max_tokens) = environment_defaults(raw.modify_params, lookup)?;
    Ok(LiteLlmSettings {
        ssl_verify: raw.ssl_verify,
        ssl_certificate: raw.ssl_certificate,
        http2: raw.http2,
        ssl_ecdh_curve: raw.ssl_ecdh_curve,
        ssl_security_level: raw.ssl_security_level,
        num_retries,
        request_timeout,
        drop_params: raw.drop_params,
        gemini_live_defer_setup: gemini_live_defer_setup(raw.gemini_live_defer_setup, lookup),
        proxy_trust: ProxyTrust {
            aiohttp_trust_env: raw.aiohttp_trust_env,
            disable_aiohttp_trust_env: raw.disable_aiohttp_trust_env,
        },
        bedrock_metadata_fields: metadata_fields(raw.bedrock_metadata_fields),
        modify_params,
        default_max_tokens,
    })
}

fn environment_defaults(
    configured: Option<bool>,
    lookup: Lookup<'_>,
) -> Result<(bool, i64), ConfigError> {
    let modify_params = match configured {
        Some(value) => value,
        None => betterlite_env::flag(
            "LITELLM_MODIFY_PARAMS",
            &lookup.lookup("LITELLM_MODIFY_PARAMS").unwrap_or_default(),
        )?
        .unwrap_or(false),
    };
    let default_max_tokens = betterlite_env::number::<i64>(
        "DEFAULT_MAX_TOKENS",
        &lookup.lookup("DEFAULT_MAX_TOKENS").unwrap_or_default(),
    )?
    .unwrap_or(4096);
    Ok((modify_params, default_max_tokens))
}

fn convert_environment(
    values: BTreeMap<String, Option<String>>,
    lookup: Lookup<'_>,
) -> Result<BTreeMap<String, Option<SecretString>>, ConfigError> {
    let resolved = values
        .into_iter()
        .map(|(key, value)| {
            let path = format!("environment_variables.{key}");
            resolve_secret(value, &path, lookup).map(|secret| (key, secret))
        })
        .collect::<Result<BTreeMap<_, _>, ConfigError>>()?;
    Ok(resolved)
}
