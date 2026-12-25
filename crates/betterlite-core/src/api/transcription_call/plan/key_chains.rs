use betterlite_config::sections::transcription_call::Settings;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use crate::api::resource_sdk_settings::live_chains::{LiveChainError, ReadAs, live_value};
use crate::api::speech_call::openai::DEFAULT_OPENAI_API_BASE;
use crate::api::transcription_call::call::TranscriptionCall;

use super::Plan;

// transcription()'s OpenAI branch reads the OpenAI key and organization for these alone; any other host stops at litellm.api_key
const OPENAI_CHAIN: [&str; 2] = ["openai", "litellm_proxy"];
const OPENAI_BASES: [&str; 2] = ["OPENAI_BASE_URL", "OPENAI_API_BASE"];

pub(in crate::api::transcription_call) struct OpenAiCredentials {
    pub api_base: String,
    pub api_key: Option<SecretString>,
    pub organization: Option<String>,
}

// the azure key chain never reads AZURE_OPENAI_API_KEY, unlike speech's
pub(in crate::api::transcription_call) struct AzureCredentials {
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub api_key: Option<SecretString>,
    pub azure_ad_token: Option<SecretString>,
}

// the azure branch reads through get_secret_str when the call runs: base, version, the token, then the key
pub(in crate::api::transcription_call) async fn azure_credentials(
    plan: &Plan,
    call: &TranscriptionCall,
    settings: &Settings,
    secrets: &LiveSecrets,
) -> Result<AzureCredentials, LiveChainError> {
    let base = [plan.api_base.as_deref(), settings.api_base.as_deref()];
    let api_base = live_value(secrets, &base, &["AZURE_API_BASE"], ReadAs::SecretStr).await?;
    let version = [call.api_version.as_deref(), settings.api_version.as_deref()];
    let api_version =
        live_value(secrets, &version, &["AZURE_API_VERSION"], ReadAs::SecretStr).await?;
    let token = [call
        .azure_ad_token
        .as_ref()
        .map(SecretString::expose_secret)];
    let azure_ad_token =
        live_value(secrets, &token, &["AZURE_AD_TOKEN"], ReadAs::SecretStr).await?;
    let keys = [&plan.api_key, &settings.api_key, &settings.azure_key]
        .map(|tier| tier.as_ref().map(SecretString::expose_secret));
    let api_key = live_value(secrets, &keys, &["AZURE_API_KEY"], ReadAs::SecretStr).await?;
    Ok(AzureCredentials {
        api_base: api_base.map(|value| value.expose_secret().to_owned()),
        api_version: api_version.map(|value| value.expose_secret().to_owned()),
        api_key,
        azure_ad_token,
    })
}

// the OpenAI transport reads base, organization, then key through get_secret when the call runs
pub(in crate::api::transcription_call) async fn openai_credentials(
    plan: &Plan,
    settings: &Settings,
    secrets: &LiveSecrets,
) -> Result<OpenAiCredentials, LiveChainError> {
    let base = [plan.api_base.as_deref(), settings.api_base.as_deref()];
    let found_base = live_value(secrets, &base, &OPENAI_BASES, ReadAs::Secret).await?;
    let api_base = found_base.map_or_else(
        || DEFAULT_OPENAI_API_BASE.to_owned(),
        |value| value.expose_secret().to_owned(),
    );
    if OPENAI_CHAIN.contains(&plan.slug.as_str()) {
        let (organization, api_key) = openai_scope(plan, settings, secrets).await?;
        return Ok(OpenAiCredentials {
            api_base,
            api_key,
            organization,
        });
    }
    // B9210: any other host stops its key chain at litellm.api_key and sends no organization
    let keys = [&plan.api_key, &settings.api_key]
        .map(|tier| tier.as_ref().map(SecretString::expose_secret));
    Ok(OpenAiCredentials {
        api_base,
        api_key: live_value(secrets, &keys, &[], ReadAs::Secret).await?,
        organization: None,
    })
}

// openai.organization, then the key chain, both of which only the OpenAI hosts reach
async fn openai_scope(
    plan: &Plan,
    settings: &Settings,
    secrets: &LiveSecrets,
) -> Result<(Option<String>, Option<SecretString>), LiveChainError> {
    let organization = [settings.organization.as_deref()];
    let found = live_value(
        secrets,
        &organization,
        &["OPENAI_ORGANIZATION"],
        ReadAs::Secret,
    )
    .await?;
    let keys = [&plan.api_key, &settings.api_key, &settings.openai_key]
        .map(|tier| tier.as_ref().map(SecretString::expose_secret));
    let api_key = live_value(secrets, &keys, &["OPENAI_API_KEY"], ReadAs::Secret).await?;
    Ok((found.map(|value| value.expose_secret().to_owned()), api_key))
}
