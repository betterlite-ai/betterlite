use std::collections::BTreeMap;

use betterlite_anthropic::credentials::{ANTHROPIC_VERSION, AnthropicSettings};
use betterlite_config::sections::anthropic_credentials::DEFAULT_API_BASE;
use betterlite_openai::edenai_common::EdenAiEnv;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use crate::api::anthropic_beta_filter::Headers;
use crate::api::messages_native_prepare::environment::carries_credential;
use crate::json_messages_policy::JsonMessagesPolicy;
use crate::native_messages_hosts::keys::{KeySources, resolve_key};

use super::{MessagesHostConfig, NativeHost};

mod tests;

const ANTHROPIC_API_KEY: &str = "ANTHROPIC_API_KEY";
const ANTHROPIC_AUTH_TOKEN: &str = "ANTHROPIC_AUTH_TOKEN";
const ANTHROPIC_API_BASE: &str = "ANTHROPIC_API_BASE";
const ANTHROPIC_BASE_URL: &str = "ANTHROPIC_BASE_URL";

// One host's per-call values: the key alias and the two base aliases in LiteLLM's fallback order
#[derive(Debug, Clone, Default)]
pub struct HostEnvironment {
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub fallback_api_base: Option<String>,
}

// everything one call's config can reach, read before its sync steps run; lookup is the map the JSON policy reads
pub struct CallSources {
    pub host: HostEnvironment,
    pub anthropic: AnthropicSettings,
    pub eden: EdenAiEnv,
    pub lookup: BTreeMap<String, String>,
}

// the call values every `or` chain starts from
pub struct SourcesRequest<'call> {
    pub api_key: Option<&'call SecretString>,
    pub api_base: Option<&'call str>,
    pub headers: &'call Headers,
    pub global_api_key: Option<&'call SecretString>,
    pub use_bearer_for_custom_base: bool,
}

// how far the Anthropic key and base chains reach on one call
#[derive(Debug, Clone, Copy)]
pub struct AnthropicReach {
    pub key: bool,
    pub base: bool,
}

struct HostNames {
    key: &'static str,
    base: &'static str,
    fallback: Option<&'static str>,
}

const DEEPSEEK: HostNames = HostNames {
    key: "DEEPSEEK_API_KEY",
    base: "DEEPSEEK_ANTHROPIC_API_BASE",
    fallback: Some("DEEPSEEK_API_BASE"),
};
const TENCENT: HostNames = HostNames {
    key: "TENCENT_API_KEY",
    base: "TENCENT_ANTHROPIC_API_BASE",
    fallback: Some("TENCENT_API_BASE"),
};
const MINIMAX: HostNames = HostNames {
    key: "MINIMAX_API_KEY",
    base: "MINIMAX_API_BASE",
    fallback: None,
};

// the Anthropic parent's chains reach no name, for the configs that never read its environment
const UNREACHED: AnthropicReach = AnthropicReach {
    key: false,
    base: false,
};

// get_secret_str in the order validate_environment and get_complete_url ask, each name only where its `or` reaches it
pub async fn read_sources(
    secrets: &LiveSecrets,
    config: &MessagesHostConfig,
    request: &SourcesRequest<'_>,
) -> Result<CallSources, SecretLookupError> {
    match config {
        MessagesHostConfig::Native(host) => native_sources(secrets, *host, request).await,
        // require_api_key reads the key name only past the call key and litellm.api_key
        MessagesHostConfig::EdenAi(policy) => {
            let reached = [request.api_key, request.global_api_key]
                .into_iter()
                .all(|key| key.is_none_or(|text| text.expose_secret().is_empty()));
            policy_sources(secrets, policy, request, reached).await
        }
        // _resolve_api_key: the call key, then the descriptor's key name, then litellm.api_key
        MessagesHostConfig::Json(policy) => {
            let reached = request
                .api_key
                .is_none_or(|key| key.expose_secret().is_empty());
            policy_sources(secrets, policy, request, reached).await
        }
        // OpenAILikeAnthropicMessagesConfig reads no environment
        MessagesHostConfig::OpenAiLike { .. } => Ok(CallSources {
            host: HostEnvironment::default(),
            anthropic: anthropic_settings(secrets, UNREACHED, request.use_bearer_for_custom_base)
                .await?,
            eden: EdenAiEnv::default(),
            lookup: BTreeMap::new(),
        }),
    }
}

// DeepSeek, Tencent and MiniMax read their own key and base names; the two inheriting hosts may reach the Anthropic key
async fn native_sources(
    secrets: &LiveSecrets,
    host: NativeHost,
    request: &SourcesRequest<'_>,
) -> Result<CallSources, SecretLookupError> {
    let (names, inherits) = match host {
        NativeHost::DeepSeek => (&DEEPSEEK, false),
        NativeHost::Tencent => (&TENCENT, true),
        NativeHost::MiniMax => (&MINIMAX, true),
    };
    let api_key = match request.api_key {
        Some(key) if !key.expose_secret().is_empty() => None,
        Some(_) | None => secrets.secret_str(names.key).await?,
    };
    let resolved = resolve_key(KeySources {
        explicit: request.api_key,
        environment: api_key.as_ref(),
        global: request.global_api_key,
    });
    // Tencent and MiniMax hand an empty chain to the Anthropic parent, which a forwarded credential header stops
    let reach = AnthropicReach {
        key: inherits && resolved.is_none() && !carries_credential(request.headers),
        base: false,
    };
    let anthropic = anthropic_settings(secrets, reach, request.use_bearer_for_custom_base).await?;
    let (api_base, fallback_api_base) = host_bases(secrets, names, request.api_base).await?;
    Ok(CallSources {
        host: HostEnvironment {
            api_key,
            api_base,
            fallback_api_base,
        },
        anthropic,
        eden: EdenAiEnv::default(),
        lookup: BTreeMap::new(),
    })
}

// AnthropicModelInfo's get_auth_header and get_api_base over the live names, for the hosts and the Anthropic arm
pub async fn anthropic_settings(
    secrets: &LiveSecrets,
    reach: AnthropicReach,
    use_bearer_for_custom_base: bool,
) -> Result<AnthropicSettings, SecretLookupError> {
    // get_auth_header tests both credential names with `is not None`, so an empty text is still sent and only a boolean drops
    let api_key = if reach.key {
        secrets.secret_if_text(ANTHROPIC_API_KEY).await?
    } else {
        None
    };
    let auth_token = if reach.key && api_key.is_none() {
        secrets.secret_if_text(ANTHROPIC_AUTH_TOKEN).await?
    } else {
        None
    };
    let api_base = if reach.base {
        secrets
            .first_str(&[ANTHROPIC_API_BASE, ANTHROPIC_BASE_URL])
            .await?
    } else {
        None
    };
    Ok(AnthropicSettings {
        api_key: api_key.map(SecretString::from),
        auth_token: auth_token.map(SecretString::from),
        api_base: api_base.map_or_else(
            || DEFAULT_API_BASE.to_owned(),
            |base| base.expose_secret().to_owned(),
        ),
        use_bearer_for_custom_base,
        anthropic_version: ANTHROPIC_VERSION.to_owned(),
    })
}

// the host's get_api_base: its base name only past an unset call base, its fallback only past an unset base answer
async fn host_bases(
    secrets: &LiveSecrets,
    names: &HostNames,
    api_base: Option<&str>,
) -> Result<(Option<String>, Option<String>), SecretLookupError> {
    if api_base.is_some_and(|base| !base.is_empty()) {
        return Ok((None, None));
    }
    let primary = secrets.secret_str(names.base).await?;
    let fallback = match names.fallback {
        Some(name) if primary.is_none() => secrets.secret_str(name).await?,
        Some(_) | None => None,
    };
    Ok((
        primary.map(|base| base.expose_secret().to_owned()),
        fallback.map(|base| base.expose_secret().to_owned()),
    ))
}

// the key name only where the config's key chain reaches it; the JSON parent reads the base name before its `or`
async fn policy_sources(
    secrets: &LiveSecrets,
    policy: &JsonMessagesPolicy,
    request: &SourcesRequest<'_>,
    key_reached: bool,
) -> Result<CallSources, SecretLookupError> {
    let config = &policy.descriptor.config;
    let mut lookup = BTreeMap::new();
    let api_key = if key_reached {
        secrets.secret_str(&config.api_key_env).await?
    } else {
        None
    };
    if let Some(key) = &api_key {
        lookup.insert(config.api_key_env.clone(), key.expose_secret().to_owned());
    }
    let api_base = match &config.api_base_env {
        Some(name) => secrets
            .secret_str(name)
            .await?
            .map(|base| base.expose_secret().to_owned()),
        None => None,
    };
    if let (Some(name), Some(base)) = (&config.api_base_env, &api_base) {
        lookup.insert(name.clone(), base.clone());
    }
    Ok(CallSources {
        host: HostEnvironment::default(),
        anthropic: anthropic_settings(secrets, UNREACHED, request.use_bearer_for_custom_base)
            .await?,
        eden: EdenAiEnv {
            api_key,
            api_base,
            global_api_key: request.global_api_key.cloned(),
        },
        lookup,
    })
}
