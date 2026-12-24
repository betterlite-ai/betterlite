use std::convert::Infallible;

use betterlite_azure::realtime::http_config::{
    RealtimeHttpSettings as AzureRealtimeSettings, realtime_calls_headers,
    validate_environment as validate_azure_environment,
};
use betterlite_config::api::realtime_http_calls::RealtimeHttpCallSettings;
use betterlite_context::resource_config_selection::realtime::{
    RealtimeHttpConfigTag, select_realtime_http_config,
};
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{ProviderIdentity, ResolvedModel};
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::realtime::http_config::{
    DEFAULT_API_BASE, RealtimeHttpSettings as OpenAiRealtimeSettings,
    validate_environment as validate_openai_environment,
};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use super::call::CallCommon;
use super::error::LiveReadError;
use crate::api::realtime_contracts::config::{BaseRealtimeHttpConfig, Environment, RealtimeUrl};
use crate::api::realtime_contracts::error::HeaderMap;

// The provider config ProviderConfigManager hands back, narrowed to the two providers that declare a realtime HTTP config.
pub enum RealtimeHttpConfig {
    OpenAi(OpenAiRealtimeSettings),
    Azure(AzureRealtimeSettings),
}

impl BaseRealtimeHttpConfig for RealtimeHttpConfig {
    type Error = Infallible;

    fn get_api_base(&self, api_base: Option<&str>) -> Result<String, Infallible> {
        Ok(match self {
            Self::OpenAi(settings) => settings.api_base(api_base),
            Self::Azure(settings) => settings.api_base(api_base),
        })
    }

    fn get_api_key(&self, api_key: Option<&str>) -> Result<String, Infallible> {
        Ok(match self {
            Self::OpenAi(settings) => settings.api_key(api_key).expose_secret().to_owned(),
            Self::Azure(settings) => settings.api_key(api_key).expose_secret().to_owned(),
        })
    }

    fn get_complete_url(
        &self,
        api_base: Option<&str>,
        _model: &str,
        api_version: Option<&str>,
    ) -> String {
        match self {
            Self::OpenAi(settings) => settings.complete_url(api_base),
            Self::Azure(settings) => settings.complete_url(api_base, api_version),
        }
    }

    fn validate_environment(&self, environment: &Environment<'_>) -> Result<HeaderMap, Infallible> {
        let headers = text_headers(environment.headers);
        let api_key = environment.api_key.map(SecretString::from);
        let validated = match self {
            Self::OpenAi(_) => validate_openai_environment(&headers, api_key.as_ref()),
            Self::Azure(_) => validate_azure_environment(&headers, api_key.as_ref()),
        };
        Ok(json_headers(&validated))
    }

    fn get_transcription_session_url(&self, url: &RealtimeUrl<'_>) -> String {
        match self {
            Self::OpenAi(settings) => settings.transcription_session_url(url.api_base),
            Self::Azure(settings) => {
                settings.transcription_session_url(url.api_base, url.api_version)
            }
        }
    }

    fn get_realtime_calls_url(&self, url: &RealtimeUrl<'_>) -> String {
        match self {
            Self::OpenAi(settings) => settings.calls_url(url.api_base),
            Self::Azure(settings) => settings.calls_url(url.api_base, url.api_version),
        }
    }

    fn get_realtime_calls_headers(&self, ephemeral_key: &str) -> HeaderMap {
        match self {
            Self::OpenAi(_) => HeaderMap::from([(
                String::from("Authorization"),
                Json::Text(format!("Bearer {ephemeral_key}")),
            )]),
            Self::Azure(_) => json_headers(&realtime_calls_headers(ephemeral_key)),
        }
    }
}

// The base, key and version the call brings: the resolved model's own first, then the caller's.
struct RawCredentials<'call> {
    api_base: Option<&'call str>,
    api_key: Option<&'call SecretString>,
    api_version: Option<&'call str>,
}

// What the environment names a call's chains end at answered; a name the call never reached stays None
struct EnvironmentAnswers {
    api_base: Option<SecretString>,
    api_key: Option<SecretString>,
    api_version: Option<SecretString>,
}

// get_secret_str(name) at the point the chain reaches it; a value set earlier in the chain leaves the name unread
pub async fn read_if_unset(
    secrets: &LiveSecrets,
    name: &'static str,
    unset: bool,
) -> Result<Option<SecretString>, LiveReadError> {
    if unset {
        secrets
            .secret_str(name)
            .await
            .map_err(|source| LiveReadError { name, source })
    } else {
        Ok(None)
    }
}

// get_api_base, get_api_key, then the URL builder's api_version, in the handler's order; an empty value falls through as Python's `or` does
async fn environment_answers(
    tag: Option<RealtimeHttpConfigTag>,
    settings: &RealtimeHttpCallSettings,
    raw: &RawCredentials<'_>,
    secrets: &LiveSecrets,
) -> Result<EnvironmentAnswers, LiveReadError> {
    let base_unset = raw.api_base.is_none_or(str::is_empty) && settings.api_base.is_none();
    let key_unset =
        raw.api_key.is_none_or(|key| key.expose_secret().is_empty()) && settings.api_key.is_none();
    let openai_key_unset = key_unset && settings.openai_key.is_none();
    let version_unset = raw.api_version.is_none_or(str::is_empty);
    Ok(match tag {
        Some(RealtimeHttpConfigTag::OpenAI) => EnvironmentAnswers {
            api_base: read_if_unset(secrets, "OPENAI_API_BASE", base_unset).await?,
            api_key: read_if_unset(secrets, "OPENAI_API_KEY", openai_key_unset).await?,
            api_version: None,
        },
        Some(RealtimeHttpConfigTag::Azure) => EnvironmentAnswers {
            api_base: read_if_unset(secrets, "AZURE_API_BASE", base_unset).await?,
            api_key: read_if_unset(secrets, "AZURE_API_KEY", key_unset).await?,
            api_version: read_if_unset(secrets, "AZURE_API_VERSION", version_unset).await?,
        },
        // without a config the base never reads the environment, and the key ends at OPENAI_API_KEY
        None => EnvironmentAnswers {
            api_base: None,
            api_key: read_if_unset(secrets, "OPENAI_API_KEY", openai_key_unset).await?,
            api_version: None,
        },
    })
}

// The config ProviderConfigManager builds for one of B157's two tags, over the globals and this call's environment answers.
fn provider_config(
    tag: RealtimeHttpConfigTag,
    settings: &RealtimeHttpCallSettings,
    answers: EnvironmentAnswers,
) -> RealtimeHttpConfig {
    match tag {
        RealtimeHttpConfigTag::OpenAI => RealtimeHttpConfig::OpenAi(OpenAiRealtimeSettings {
            litellm_api_base: settings.api_base.clone(),
            litellm_api_key: settings.api_key.clone(),
            litellm_openai_key: settings.openai_key.clone(),
            openai_api_base: answers.api_base.map(|text| text.expose_secret().to_owned()),
            openai_api_key: answers.api_key,
        }),
        RealtimeHttpConfigTag::Azure => RealtimeHttpConfig::Azure(AzureRealtimeSettings {
            litellm_api_base: settings.api_base.clone(),
            litellm_api_key: settings.api_key.clone(),
            azure_api_base: answers.api_base.map(|text| text.expose_secret().to_owned()),
            azure_api_key: answers.api_key,
            azure_api_version: answers
                .api_version
                .map(|text| text.expose_secret().to_owned()),
        }),
    }
}

// _get_realtime_http_provider_config's return: the config, the base with its trailing slashes gone, and the key.
pub struct RealtimeHttpCredentials {
    pub config: Option<RealtimeHttpConfig>,
    pub api_base: String,
    pub api_key: String,
}

// The selection: only a provider LiteLLM lists reaches ProviderConfigManager, and only B157's two tags have a config.
pub async fn credentials(
    resolved: &ResolvedModel,
    settings: &RealtimeHttpCallSettings,
    common: &CallCommon<'_>,
    secrets: &LiveSecrets,
) -> Result<RealtimeHttpCredentials, LiveReadError> {
    let raw = RawCredentials {
        api_base: resolved.api_base.as_deref().or(common.api_base),
        api_key: resolved.api_key.as_ref().or(common.api_key),
        api_version: common.api_version,
    };
    let tag = match &resolved.provider {
        ProviderIdentity::Known(provider) => select_realtime_http_config("", *provider),
        ProviderIdentity::Anyscale | ProviderIdentity::Custom(_) => None,
    };
    let answers = environment_answers(tag, settings, &raw, secrets).await?;
    let Some(selected) = tag else {
        return Ok(unconfigured(settings, &raw, answers.api_key.as_ref()));
    };
    let config = provider_config(selected, settings, answers);
    let api_base = config.get_api_base(raw.api_base).unwrap_or_default();
    let api_key = config
        .get_api_key(raw.api_key.map(SecretString::expose_secret))
        .unwrap_or_default();
    Ok(RealtimeHttpCredentials {
        config: Some(config),
        api_base: api_base.trim_end_matches('/').to_owned(),
        api_key,
    })
}

// No provider config: the raw base, the global one or OpenAI's default, and the raw key, both globals, then OPENAI_API_KEY.
fn unconfigured(
    settings: &RealtimeHttpCallSettings,
    raw: &RawCredentials<'_>,
    environment_key: Option<&SecretString>,
) -> RealtimeHttpCredentials {
    let api_base = raw
        .api_base
        .or(settings.api_base.as_deref())
        .unwrap_or(DEFAULT_API_BASE);
    let api_key = raw
        .api_key
        .or(settings.api_key.as_ref())
        .or(settings.openai_key.as_ref())
        .or(environment_key)
        .map(|secret| secret.expose_secret().to_owned())
        .unwrap_or_default();
    RealtimeHttpCredentials {
        config: None,
        api_base: api_base.trim_end_matches('/').to_owned(),
        api_key,
    }
}

// HTTP header values are text; the realtime HTTP handlers pass no inbound headers at all.
fn text_headers(headers: &HeaderMap) -> Headers {
    headers
        .iter()
        .filter_map(|(name, value)| match value {
            Json::Text(text) => Some((name.clone(), text.clone())),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        })
        .collect()
}

fn json_headers(headers: &Headers) -> HeaderMap {
    headers
        .iter()
        .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
        .collect()
}
