use std::collections::BTreeMap;

use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_openai::edenai_common::EdenAiEnv;
use betterlite_secret_managers::secret_lookup::SecretValue;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use super::{MessagesHostConfig, NativeHost};
use crate::api::anthropic_beta_filter::Headers;
use crate::api::messages_native_prepare::environment::carries_credential;
use crate::json_messages_policy::JsonMessagesPolicy;
use crate::native_messages_hosts::keys::{KeySources, resolve_key};

mod http_manager;
mod tests;

#[derive(Debug, Clone, Default)]
pub struct HostEnvironment {
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub fallback_api_base: Option<String>,
}

#[derive(Default)]
pub struct CallSources {
    pub host: HostEnvironment,
    pub anthropic: AnthropicSettings,
    pub eden: EdenAiEnv,
    pub lookup: CallLookup,
}

#[derive(Debug, Default)]
pub struct CallLookup {
    values: BTreeMap<String, SecretString>,
}

impl EnvironmentLookup for CallLookup {
    fn lookup(&self, name: &str) -> Option<String> {
        self.values
            .get(name)
            .map(|value| value.expose_secret().to_owned())
    }
}

#[derive(Clone, Copy)]
pub enum HostStep<'call> {
    Request(&'call Headers),
    // A standalone get_complete_url has no preceding credential validation.
    UrlOnly,
}

#[derive(Clone, Copy)]
pub struct SourceRequest<'call> {
    pub api_key: Option<&'call SecretString>,
    pub api_base: Option<&'call str>,
    pub step: HostStep<'call>,
    pub global_api_key: Option<&'call SecretString>,
    pub use_bearer_for_custom_base: bool,
}

#[derive(Clone, Copy)]
pub struct AnthropicReads {
    pub key: bool,
    pub base: bool,
}

struct NativeNames {
    key: &'static str,
    base: &'static str,
    fallback: Option<&'static str>,
}

const fn secret_names(host: NativeHost) -> NativeNames {
    match host {
        NativeHost::DeepSeek => NativeNames {
            key: "DEEPSEEK_API_KEY",
            base: "DEEPSEEK_ANTHROPIC_API_BASE",
            fallback: Some("DEEPSEEK_API_BASE"),
        },
        NativeHost::Tencent => NativeNames {
            key: "TENCENT_API_KEY",
            base: "TENCENT_ANTHROPIC_API_BASE",
            fallback: Some("TENCENT_API_BASE"),
        },
        NativeHost::MiniMax => NativeNames {
            key: "MINIMAX_API_KEY",
            base: "MINIMAX_API_BASE",
            fallback: None,
        },
    }
}

impl SourceRequest<'_> {
    fn needs_key(&self) -> bool {
        matches!(self.step, HostStep::Request(_))
            && self
                .api_key
                .is_none_or(|key| key.expose_secret().is_empty())
    }
}

pub async fn read_sources(
    secrets: &LiveSecrets,
    config: &MessagesHostConfig,
    request: SourceRequest<'_>,
) -> Result<CallSources, SecretLookupError> {
    let adapted = http_manager::for_call(secrets);
    let reader = adapted.as_ref().unwrap_or(secrets);
    let mut sources = CallSources::default();
    match config {
        MessagesHostConfig::Native(host) => {
            sources.read_native(reader, *host, request).await?;
        }
        MessagesHostConfig::EdenAi(policy) | MessagesHostConfig::Json(policy) => {
            let eden = matches!(config, MessagesHostConfig::EdenAi(_));
            sources.read_json(reader, policy, request, eden).await?;
        }
        MessagesHostConfig::OpenAiLike { .. } => {}
    }
    sources.anthropic.use_bearer_for_custom_base = request.use_bearer_for_custom_base;
    Ok(sources)
}

impl CallSources {
    async fn read_native(
        &mut self,
        secrets: &LiveSecrets,
        host: NativeHost,
        request: SourceRequest<'_>,
    ) -> Result<(), SecretLookupError> {
        let names = secret_names(host);
        if request.needs_key() {
            self.host.api_key = secrets.secret_str(names.key).await?;
        }
        let keys = KeySources {
            explicit: request.api_key,
            environment: self.host.api_key.as_ref(),
            global: request.global_api_key,
        };
        if let HostStep::Request(headers) = request.step
            && host != NativeHost::DeepSeek
            && resolve_key(keys).is_none()
            && !carries_credential(headers)
            && !read_credentials(secrets, &mut self.anthropic).await?
        {
            return Ok(());
        }
        if request.api_base.is_none_or(str::is_empty) {
            self.host.api_base = read_base(secrets, names.base).await?;
            if self.host.api_base.is_none()
                && let Some(name) = names.fallback
            {
                self.host.fallback_api_base = read_base(secrets, name).await?;
            }
        }
        Ok(())
    }

    async fn read_json(
        &mut self,
        secrets: &LiveSecrets,
        policy: &JsonMessagesPolicy,
        request: SourceRequest<'_>,
        eden: bool,
    ) -> Result<(), SecretLookupError> {
        let config = &policy.descriptor.config;
        // Eden checks the global key before its own name. The JSON parent checks it last.
        let global_first = eden
            && request
                .global_api_key
                .is_some_and(|key| !key.expose_secret().is_empty());
        if eden {
            self.eden.global_api_key = request.global_api_key.cloned();
        }
        if !global_first && request.needs_key() {
            let name = &config.api_key_env;
            if eden {
                self.eden.api_key = credential(secrets, name).await?;
            }
            if eden && self.eden.api_key.is_none() {
                return Ok(());
            }
            // Eden accepts empty text, then the JSON parent's `or` reads the name again.
            let key = match &self.eden.api_key {
                Some(text) if !text.expose_secret().is_empty() => Some(text.clone()),
                Some(_) | None => credential(secrets, name).await?,
            };
            if let Some(value) = key {
                self.lookup.values.insert(name.clone(), value);
            }
        }
        // The JSON parent reads the base name even when the explicit base wins.
        if let Some(name) = &config.api_base_env
            && let Some(base) = secrets.secret_str(name).await?
        {
            if eden {
                self.eden.api_base = Some(base.expose_secret().to_owned());
            }
            self.lookup.values.insert(name.clone(), base);
        }
        Ok(())
    }
}

async fn credential(
    secrets: &LiveSecrets,
    name: &str,
) -> Result<Option<SecretString>, SecretLookupError> {
    let snapshot = secrets.environment.lock().await.clone();
    match secrets.lookup.get_secret(&snapshot, name, None).await? {
        Some(SecretValue::Text(text)) => Ok(Some(text)),
        Some(SecretValue::Bool(_)) | None => Ok(None),
    }
}

async fn read_base(secrets: &LiveSecrets, name: &str) -> Result<Option<String>, SecretLookupError> {
    Ok(secrets
        .secret_str(name)
        .await?
        .map(|base| base.expose_secret().to_owned()))
}

async fn read_credentials(
    secrets: &LiveSecrets,
    settings: &mut AnthropicSettings,
) -> Result<bool, SecretLookupError> {
    // Anthropic checks for None, so even an empty text is a credential.
    if let Some(key) = credential(secrets, "ANTHROPIC_API_KEY").await? {
        settings.api_key = Some(key);
    } else if let Some(token) = credential(secrets, "ANTHROPIC_AUTH_TOKEN").await? {
        settings.auth_token = Some(token);
    } else {
        return Ok(false);
    }
    Ok(true)
}

pub async fn anthropic_settings(
    secrets: &LiveSecrets,
    reads: AnthropicReads,
) -> Result<AnthropicSettings, SecretLookupError> {
    let adapted = http_manager::for_call(secrets);
    let reader = adapted.as_ref().unwrap_or(secrets);
    let mut settings = AnthropicSettings::default();
    if reads.key && !read_credentials(reader, &mut settings).await? {
        return Ok(settings);
    }
    if reads.base
        && let Some(base) = reader
            .first_str(&["ANTHROPIC_API_BASE", "ANTHROPIC_BASE_URL"])
            .await?
    {
        base.expose_secret().clone_into(&mut settings.api_base);
    }
    Ok(settings)
}
