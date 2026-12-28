use betterlite_config::sections::hosted_platform_keys::Settings;
use betterlite_openai::cloudflare_chat;
use betterlite_openai::groq_chat;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use secrecy::{ExposeSecret, SecretString};

use crate::operation::OperationError;
use crate::provider::credentials::{Passed, Purpose, Resolved, read_failure};

use super::context::{first_nonempty, first_secret};
use super::gateway::HostedPlatform;

const GROQ_API_BASE: &str = "GROQ_API_BASE";
const GROQ_API_KEY: &str = "GROQ_API_KEY";
const CLOUDFLARE_API_KEY: &str = "CLOUDFLARE_API_KEY";
const CLOUDFLARE_API_BASE: &str = "CLOUDFLARE_API_BASE";
const CLOUDFLARE_ACCOUNT_ID: &str = "CLOUDFLARE_ACCOUNT_ID";
const FIREWORKS_AI_API_KEY: &str = "FIREWORKS_AI_API_KEY";

// main.py's two readers: get_secret turns "true" into a bool the str slot refuses, get_secret_str answers None for one
#[derive(Debug, Clone, Copy)]
enum Read {
    Secret(&'static str),
    SecretStr(&'static str),
}

// one call's sources for its chains: what the call passed, litellm's settings, and the live reader for the variables
#[derive(Clone, Copy)]
struct Chain<'call> {
    passed: Passed<'call>,
    keys: &'call Settings,
    secrets: &'call LiveSecrets,
}

impl Chain<'_> {
    // the first set source of an `or` chain, or else the variable, which is read only then
    async fn read<const N: usize>(
        self,
        sources: [Option<&SecretString>; N],
        read: Read,
    ) -> Result<Option<SecretString>, OperationError> {
        if let Some(found) = first_secret(sources) {
            return Ok(Some(found));
        }
        match read {
            Read::Secret(name) => self.secrets.secret_text(name).await.map_err(read_failure),
            Read::SecretStr(name) => self.secrets.secret_str(name).await.map_err(|source| {
                read_failure(SecretTextError::Lookup {
                    name: name.to_owned(),
                    source,
                })
            }),
        }
    }

    // the passed base, litellm.api_base, then the provider's own base variable
    async fn base(self, name: &'static str) -> Result<Option<String>, OperationError> {
        let named = first_nonempty([self.passed.api_base, self.keys.api_base.as_deref()])
            .map(SecretString::from);
        let base = self.read([named.as_ref()], Read::Secret(name)).await?;
        Ok(base.map(|text| text.expose_secret().to_owned()))
    }
}

// the provider variables the Groq and Cloudflare chat arms and the Fireworks embedding arm fall back to, each read only when every source before it is unset
pub async fn resolve(
    platform: HostedPlatform,
    purpose: Purpose,
    passed: Passed<'_>,
    keys: &Settings,
    secrets: &LiveSecrets,
) -> Result<Resolved, OperationError> {
    let chain = Chain {
        passed,
        keys,
        secrets,
    };
    match (platform, purpose) {
        (HostedPlatform::Groq, Purpose::Chat) => groq(chain).await,
        (HostedPlatform::Cloudflare, Purpose::Chat) => cloudflare(chain).await,
        (HostedPlatform::FireworksAi, Purpose::Embedding) => {
            let sources = [passed.api_key, keys.api_key.as_ref()];
            let api_key = chain
                .read(sources, Read::SecretStr(FIREWORKS_AI_API_KEY))
                .await?;
            Ok(Resolved {
                api_key,
                api_base: None,
            })
        }
        // their names are get_llm_provider's, which the attempt already read
        (
            HostedPlatform::Groq
            | HostedPlatform::Cloudflare
            | HostedPlatform::FireworksAi
            | HostedPlatform::TogetherAi
            | HostedPlatform::Perplexity
            | HostedPlatform::NvidiaNim,
            Purpose::Chat | Purpose::Embedding,
        ) => Ok(Resolved {
            api_key: None,
            api_base: None,
        }),
    }
}

// _complete_groq reads the base chain before the key chain, and falls back to the public base
async fn groq(chain: Chain<'_>) -> Result<Resolved, OperationError> {
    let api_base = chain.base(GROQ_API_BASE).await?;
    let sources = [
        chain.passed.api_key,
        chain.keys.api_key.as_ref(),
        chain.keys.groq_key.as_ref(),
    ];
    Ok(Resolved {
        api_key: chain.read(sources, Read::Secret(GROQ_API_KEY)).await?,
        api_base: Some(api_base.unwrap_or_else(|| String::from(groq_chat::DEFAULT_API_BASE))),
    })
}

// _complete_cloudflare reads the key chain before the base chain, and its config reads CLOUDFLARE_ACCOUNT_ID only when no base is left
async fn cloudflare(chain: Chain<'_>) -> Result<Resolved, OperationError> {
    let sources = [
        chain.passed.api_key,
        chain.keys.cloudflare_api_key.as_ref(),
        chain.keys.api_key.as_ref(),
    ];
    let api_key = chain
        .read(sources, Read::Secret(CLOUDFLARE_API_KEY))
        .await?;
    if let Some(base) = chain.base(CLOUDFLARE_API_BASE).await? {
        return Ok(Resolved {
            api_key,
            api_base: Some(base),
        });
    }
    let answered = chain
        .read([], Read::SecretStr(CLOUDFLARE_ACCOUNT_ID))
        .await?;
    let account_id = answered.as_ref().map(ExposeSecret::expose_secret);
    // a missing or blank account id leaves the base unset, so the arm's complete_url raises it through its own error mapping
    let api_base = cloudflare_chat::complete_url(None, account_id).ok();
    Ok(Resolved { api_key, api_base })
}
