use std::collections::BTreeMap;

use betterlite_anthropic::credentials::AnthropicSettings;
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
    pub lookup: BTreeMap<String, String>,
}

#[derive(Clone, Copy)]
pub struct SourceRequest<'call> {
    pub api_key: Option<&'call SecretString>,
    pub api_base: Option<&'call str>,
    pub headers: &'call Headers,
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

impl NativeHost {
    const fn secret_names(self) -> NativeNames {
        match self {
            Self::DeepSeek => NativeNames {
                key: "DEEPSEEK_API_KEY",
                base: "DEEPSEEK_ANTHROPIC_API_BASE",
                fallback: Some("DEEPSEEK_API_BASE"),
            },
            Self::Tencent => NativeNames {
                key: "TENCENT_API_KEY",
                base: "TENCENT_ANTHROPIC_API_BASE",
                fallback: Some("TENCENT_API_BASE"),
            },
            Self::MiniMax => NativeNames {
                key: "MINIMAX_API_KEY",
                base: "MINIMAX_API_BASE",
                fallback: None,
            },
        }
    }
}

impl SourceRequest<'_> {
    async fn read_key(
        &self,
        secrets: &LiveSecrets,
        name: &str,
    ) -> Result<Option<SecretString>, SecretLookupError> {
        if self
            .api_key
            .is_some_and(|key| !key.expose_secret().is_empty())
        {
            return Ok(None);
        }
        secrets.secret_str(name).await
    }
}

pub async fn read_sources(
    secrets: &LiveSecrets,
    config: &MessagesHostConfig,
    request: SourceRequest<'_>,
) -> Result<CallSources, SecretLookupError> {
    let mut sources = CallSources::default();
    match config {
        MessagesHostConfig::Native(host) => {
            sources.read_native(secrets, *host, request).await?;
        }
        MessagesHostConfig::EdenAi(policy) | MessagesHostConfig::Json(policy) => {
            let eden = matches!(config, MessagesHostConfig::EdenAi(_));
            sources.read_json(secrets, policy, request, eden).await?;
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
        let names = host.secret_names();
        self.host.api_key = request.read_key(secrets, names.key).await?;
        let keys = KeySources {
            explicit: request.api_key,
            environment: self.host.api_key.as_ref(),
            global: request.global_api_key,
        };
        if host != NativeHost::DeepSeek
            && resolve_key(keys).is_none()
            && !carries_credential(request.headers)
        {
            let reads = AnthropicReads {
                key: true,
                base: false,
            };
            self.anthropic = anthropic_settings(secrets, reads).await?;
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
        let api_key = if global_first {
            None
        } else {
            request.read_key(secrets, &config.api_key_env).await?
        };
        if let Some(key) = &api_key {
            self.lookup
                .insert(config.api_key_env.clone(), key.expose_secret().to_owned());
        }
        // The JSON parent reads the base name even when the explicit base wins.
        let mut api_base = None;
        if let Some(name) = &config.api_base_env {
            api_base = read_base(secrets, name).await?;
            if let Some(base) = &api_base {
                self.lookup.insert(name.clone(), base.clone());
            }
        }
        if eden {
            self.eden = EdenAiEnv {
                api_key,
                api_base,
                global_api_key: request.global_api_key.cloned(),
            };
        }
        Ok(())
    }
}

async fn read_base(secrets: &LiveSecrets, name: &str) -> Result<Option<String>, SecretLookupError> {
    Ok(secrets
        .secret_str(name)
        .await?
        .map(|base| base.expose_secret().to_owned()))
}

pub async fn anthropic_settings(
    secrets: &LiveSecrets,
    reads: AnthropicReads,
) -> Result<AnthropicSettings, SecretLookupError> {
    let mut settings = AnthropicSettings::default();
    if reads.key {
        // Anthropic checks for None, so even an empty text is a credential.
        if let Some(SecretValue::Text(key)) = secrets.secret("ANTHROPIC_API_KEY").await? {
            settings.api_key = Some(key);
        } else if let Some(SecretValue::Text(token)) =
            secrets.secret("ANTHROPIC_AUTH_TOKEN").await?
        {
            settings.auth_token = Some(token);
        }
    }
    if reads.base
        && let Some(base) = secrets
            .first_str(&["ANTHROPIC_API_BASE", "ANTHROPIC_BASE_URL"])
            .await?
    {
        base.expose_secret().clone_into(&mut settings.api_base);
    }
    Ok(settings)
}
