mod tests;

use std::collections::BTreeMap;
use std::mem;

use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::metadata::identity::Mode;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use crate::env_integer::timeout::RequestTimeout;
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_integer, parse_money, resolve_number, resolve_secret, resolve_string};
use crate::sections::Section;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    #[serde(rename = "litellm_settings")]
    settings: RawSettings,
    #[serde(default, rename = "model_list")]
    deployments: Vec<RawDeployment>,
}

#[derive(Debug, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    litellm_params: RawOptions,
    #[serde(default)]
    model_info: RawInfo,
}

#[derive(Debug, Default, Deserialize)]
struct RawInfo {
    mode: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawOptions {
    model: Option<String>,
    custom_llm_provider: Option<String>,
    voice: Option<DeploymentVoice>,
    extra_headers: Option<IndexMap<String, String>>,
    response_format: Option<Json>,
    speed: Option<RawNumber>,
}

#[derive(Debug, Clone, Default)]
pub struct DeploymentOptions {
    pub voice: Option<DeploymentVoice>,
    pub extra_headers: Option<IndexMap<String, String>>,
    // The chat view validates object formats. Speech consumes the text form.
    pub response_format: Option<Json>,
    pub speed: Option<Decimal>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum DeploymentVoice {
    Name(String),
    Options(JsonObject),
}

// every litellm_settings key speech reads as a module global, plus the two numbers it resolves
#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    #[serde(default)]
    disable_aiohttp_transport: bool,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    openai_key: Option<SecretString>,
    organization: Option<String>,
    project: Option<String>,
    azure_key: Option<SecretString>,
    api_version: Option<String>,
    headers: Option<BTreeMap<String, String>>,
    num_retries: Option<RawNumber>,
    request_timeout: Option<RawNumber>,
}

// the litellm globals speech reads, with the environment tiers get_secret would resolve
#[derive(Debug, Clone)]
pub struct Settings {
    // Keep the original model_list order so defaults follow the selected deployment.
    pub deployments: Box<[DeploymentOptions]>,
    pub disable_aiohttp_transport: bool,
    pub request_timeout_seconds: f64,
    pub num_retries: Option<u32>,
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub openai_key: Option<SecretString>,
    pub organization: Option<String>,
    pub project: Option<String>,
    pub azure_key: Option<SecretString>,
    pub api_version: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
    pub openai_base_url: Option<String>,
    pub openai_api_base: Option<String>,
    pub openai_api_key: Option<SecretString>,
    pub openai_organization: Option<String>,
    pub openai_project: Option<String>,
    pub azure_api_base: Option<String>,
    pub azure_api_version: Option<String>,
    pub azure_openai_api_key: Option<SecretString>,
    pub azure_api_key: Option<SecretString>,
    pub azure_ad_token: Option<SecretString>,
}

impl Default for Settings {
    fn default() -> Self {
        Self::from_environment(&BTreeMap::<String, String>::new())
    }
}

impl Settings {
    fn from_environment<L>(lookup: &L) -> Self
    where
        L: EnvironmentLookup,
    {
        Self {
            deployments: Box::default(),
            disable_aiohttp_transport: false,
            request_timeout_seconds: RequestTimeout::DEFAULT_SECONDS,
            num_retries: None,
            api_base: None,
            api_key: None,
            openai_key: None,
            organization: None,
            project: None,
            azure_key: None,
            api_version: None,
            headers: None,
            openai_base_url: lookup
                .lookup("OPENAI_BASE_URL")
                .filter(|value| !value.is_empty()),
            openai_api_base: lookup
                .lookup("OPENAI_API_BASE")
                .filter(|value| !value.is_empty()),
            openai_api_key: environment_secret(lookup, "OPENAI_API_KEY"),
            openai_organization: lookup
                .lookup("OPENAI_ORGANIZATION")
                .filter(|value| !value.is_empty()),
            openai_project: lookup
                .lookup("OPENAI_PROJECT")
                .filter(|value| !value.is_empty()),
            azure_api_base: lookup
                .lookup("AZURE_API_BASE")
                .filter(|value| !value.is_empty()),
            azure_api_version: lookup
                .lookup("AZURE_API_VERSION")
                .filter(|value| !value.is_empty()),
            azure_openai_api_key: environment_secret(lookup, "AZURE_OPENAI_API_KEY"),
            azure_api_key: environment_secret(lookup, "AZURE_API_KEY"),
            azure_ad_token: environment_secret(lookup, "AZURE_AD_TOKEN"),
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let settings = self.settings;
        let mut resolved = Settings::from_environment(lookup);
        resolved.deployments = configured_deployments(self.deployments, lookup)?;
        resolved.disable_aiohttp_transport = settings.disable_aiohttp_transport;
        resolved.request_timeout_seconds =
            RequestTimeout::resolve_configured(settings.request_timeout, lookup)?.seconds;
        resolved.num_retries = resolve_number(
            settings.num_retries,
            "litellm_settings.num_retries",
            lookup,
            parse_integer,
        )?;
        resolved.api_base = resolved_text(settings.api_base, "litellm_settings.api_base", lookup)?;
        resolved.api_key = resolve_secret(settings.api_key, "litellm_settings.api_key", lookup)?;
        resolved.openai_key =
            resolve_secret(settings.openai_key, "litellm_settings.openai_key", lookup)?;
        resolved.organization = resolved_text(
            settings.organization,
            "litellm_settings.organization",
            lookup,
        )?;
        resolved.project = resolved_text(settings.project, "litellm_settings.project", lookup)?;
        resolved.azure_key =
            resolve_secret(settings.azure_key, "litellm_settings.azure_key", lookup)?;
        resolved.api_version =
            resolved_text(settings.api_version, "litellm_settings.api_version", lookup)?;
        resolved.headers = settings.headers;
        Ok(resolved)
    }
}

fn configured_deployments<L>(
    entries: Vec<RawDeployment>,
    lookup: &L,
) -> Result<Box<[DeploymentOptions]>, ConfigError>
where
    L: EnvironmentLookup,
{
    let mut defaults = Vec::with_capacity(entries.len());
    let mut catalog = BundledCatalog::default();
    for (index, entry) in entries.into_iter().enumerate() {
        let mut options = entry.litellm_params;
        let path = |name| format!("model_list.{index}.litellm_params.{name}");
        if let Some(DeploymentVoice::Name(name)) = options.voice.as_mut() {
            *name = resolve_string(mem::take(name), &path("voice"), lookup)?;
        }
        if let Some(Json::Text(format)) = options.response_format.as_mut() {
            let field = |key, value| resolved_text(value, &path(key), lookup);
            let model = field("model", options.model)?.unwrap_or_default();
            let given = field("custom_llm_provider", options.custom_llm_provider)?;
            let (id, name) = model.split_once('/').unwrap_or(("", &model));
            let provider = given.as_deref().filter(|key| !key.is_empty()).unwrap_or(id);
            let mode_path = format!("model_list.{index}.model_info.mode");
            let explicit = entry.model_info.mode.filter(|_| provider == "minimax");
            let mode = resolved_text(explicit, &mode_path, lookup)?;
            let minimax =
                provider == "minimax" && speech_mode(&model, name, mode.as_deref(), &mut catalog);
            if provider != "runwayml" && !minimax {
                return Err(ConfigError::InvalidScalar {
                    path: path("response_format"),
                    value: false,
                });
            }
            *format = resolve_string(mem::take(format), &path("response_format"), lookup)?;
        }
        defaults.push(DeploymentOptions {
            voice: options.voice,
            extra_headers: options.extra_headers,
            response_format: options.response_format,
            speed: resolve_number(options.speed, &path("speed"), lookup, parse_money)?,
        });
    }
    Ok(defaults.into_boxed_slice())
}

fn speech_mode(model: &str, name: &str, mode: Option<&str>, catalog: &mut BundledCatalog) -> bool {
    if let Some(kind) = mode {
        return kind == "audio_speech";
    }
    name.starts_with("speech-")
        || catalog.get().metadata(model).and_then(|row| row.mode) == Some(Mode::AudioSpeech)
}

fn resolved_text<L>(
    value: Option<String>,
    path: &str,
    lookup: &L,
) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    value
        .map(|text| resolve_string(text, path, lookup))
        .transpose()
}

// get_secret treats an empty variable as unset, so the chain never sees ""
fn environment_secret<L>(lookup: &L, name: &str) -> Option<SecretString>
where
    L: EnvironmentLookup,
{
    lookup
        .lookup(name)
        .filter(|value| !value.is_empty())
        .map(SecretString::from)
}
