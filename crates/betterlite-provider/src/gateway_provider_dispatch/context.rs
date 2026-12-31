use betterlite_openai::edenai_common::EdenAiEnv;
use std::collections::BTreeMap;
use std::time::Duration;

use super::error::DispatchError;
use betterlite_config::sections::gateway_provider_keys::Settings as SectionSettings;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::message_content::Message;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use secrecy::{ExposeSecret as _, SecretString};

use crate::agent_platform_dispatch::context::headers_or_global;

pub const DEFAULT_SITE_URL: &str = "https://litellm.ai";
pub const DEFAULT_APP_NAME: &str = "liteLLM";

// the gateway_provider_keys section's values borrowed for one call
#[derive(Debug, Clone, Copy, Default)]
pub struct DispatchSettings<'settings> {
    pub api_base: Option<&'settings str>,
    pub api_key: Option<&'settings SecretString>,
    pub headers: Option<&'settings BTreeMap<String, String>>,
    pub openrouter_key: Option<&'settings SecretString>,
}

impl<'settings> From<&'settings SectionSettings> for DispatchSettings<'settings> {
    fn from(settings: &'settings SectionSettings) -> Self {
        Self {
            api_base: settings.api_base.as_deref(),
            api_key: settings.api_key.as_ref(),
            headers: settings.headers.as_ref(),
            openrouter_key: settings.openrouter_key.as_ref(),
        }
    }
}

pub(super) async fn read_str(
    secrets: &LiveSecrets,
    name: &'static str,
) -> Result<Option<SecretString>, SecretTextError> {
    secrets
        .secret_str(name)
        .await
        .map_err(|source| SecretTextError::Lookup {
            name: name.to_owned(),
            source,
        })
}

pub enum EdenLookup {
    Chat,
    Authenticated,
}

async fn eden_base(
    secrets: &LiveSecrets,
    api_base: Option<&str>,
) -> Result<Option<String>, SecretTextError> {
    if api_base.is_some_and(|base| !base.is_empty()) {
        return Ok(None);
    }
    Ok(read_str(secrets, "EDENAI_API_BASE")
        .await?
        .map(|base| base.expose_secret().to_owned()))
}

impl EdenLookup {
    pub async fn environment(
        self,
        secrets: &LiveSecrets,
        api_key: Option<&SecretString>,
        global_key: Option<&SecretString>,
        api_base: Option<&str>,
    ) -> Result<EdenAiEnv, SecretTextError> {
        let mut env = EdenAiEnv::default();
        let passed = api_key.filter(|key| !key.expose_secret().is_empty());
        if passed.is_none() {
            env.global_api_key = first_secret([global_key]);
        }
        let base = eden_base(secrets, api_base);
        if passed.or(env.global_api_key.as_ref()).is_some() {
            env.api_base = base.await?;
            return Ok(env);
        }
        let key = read_str(secrets, "EDENAI_API_KEY");
        match self {
            Self::Chat => {
                env.api_base = base.await?;
                env.api_key = key.await?;
            }
            Self::Authenticated => {
                env.api_key = key.await?;
                // Leave the missing-key error to the provider's existing authentication check.
                if env.api_key.is_none() {
                    return Ok(env);
                }
                env.api_base = base.await?;
            }
        }
        Ok(env)
    }
}

// the first non-empty value of an "a or b or c" chain, since an empty string falls through in LiteLLM
#[rustfmt::skip]
pub(super) fn first_nonempty<const N: usize>(candidates: [Option<&str>; N]) -> Option<String> {
    candidates.into_iter().flatten()
        .find(|value| !value.is_empty()).map(str::to_owned)
}

#[rustfmt::skip]
pub(super) fn first_secret<const N: usize>(candidates: [Option<&SecretString>; N]) -> Option<SecretString> {
    candidates.into_iter().flatten()
        .find(|value| !value.expose_secret().is_empty()).cloned()
}

// the referer pair, then the request headers else litellm.headers laid on top when they are not empty
pub(super) async fn referer_headers(
    secrets: &LiveSecrets,
    headers: Option<&BTreeMap<String, String>>,
    global: Option<&BTreeMap<String, String>>,
) -> Result<BTreeMap<String, String>, DispatchError> {
    let site = secrets.secret_text("OR_SITE_URL").await?.map_or_else(
        || DEFAULT_SITE_URL.to_owned(),
        |value| value.expose_secret().to_owned(),
    );
    let app = secrets.secret_text("OR_APP_NAME").await?.map_or_else(
        || DEFAULT_APP_NAME.to_owned(),
        |value| value.expose_secret().to_owned(),
    );
    let mut resolved = BTreeMap::from([
        ("HTTP-Referer".to_owned(), site),
        ("X-Title".to_owned(), app),
    ]);
    if let Some(overlay) = headers_or_global(headers.cloned(), global) {
        resolved.extend(overlay);
    }
    Ok(resolved)
}

pub struct DispatchContext<'request> {
    pub acompletion: bool,
    pub api_base: Option<&'request str>,
    pub api_key: Option<&'request SecretString>,
    pub custom_llm_provider: &'request str,
    // litellm.OpenrouterConfig.get_config(); a public Vercel call merges no class config
    pub class_config: &'request Object,
    pub headers: Option<&'request BTreeMap<String, String>>,
    pub litellm_params: &'request Object,
    pub messages: &'request [Message],
    pub model: &'request str,
    pub optional_params: &'request Object,
    pub stream: Option<bool>,
    pub timeout: Option<Duration>,
    pub settings: DispatchSettings<'request>,
    pub secrets: &'request LiveSecrets,
}
