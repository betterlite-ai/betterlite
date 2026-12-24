use betterlite_config::sections::transcription_call::Settings;
use secrecy::{ExposeSecret as _, SecretString};

use crate::api::resource_sdk_settings::{ResourceSdkRequestOptions, ResourceSdkSettings};
use crate::api::transcription_call::call::TranscriptionCall;

use super::Plan;

// transcription()'s OpenAI branch reads the OpenAI key and organization for these alone; any other host stops at litellm.api_key
const OPENAI_CHAIN: [&str; 2] = ["openai", "litellm_proxy"];

// the request scope both credential chains read; only these three fields ever come from the caller
fn sdk_options(plan: &Plan, api_version: Option<String>) -> ResourceSdkRequestOptions {
    ResourceSdkRequestOptions {
        api_base: plan.api_base.clone(),
        api_version,
        api_key: plan.api_key.clone(),
        organization: None,
        vertex_project: None,
        vertex_location: None,
        vertex_credentials: None,
    }
}

// the two branches main selects before any provider config: which one, and the credentials it carries
#[derive(Clone, Copy)]
pub(in crate::api::transcription_call) enum CredentialScheme {
    Azure,
    OpenAi,
}

pub(in crate::api::transcription_call) enum BranchCredentials {
    Azure(AzureCredentials),
    OpenAi(OpenAiCredentials),
}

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

pub(in crate::api::transcription_call) fn credentials(
    scheme: CredentialScheme,
    plan: &Plan,
    call: &TranscriptionCall,
    settings: &Settings,
) -> BranchCredentials {
    let resolved = ResourceSdkSettings::from(settings);
    match scheme {
        CredentialScheme::Azure => {
            let options = sdk_options(plan, call.api_version.clone());
            BranchCredentials::Azure(AzureCredentials {
                api_base: resolved.azure_base(&options).map(str::to_owned),
                api_version: resolved.azure_version(&options).map(str::to_owned),
                api_key: first_secret([
                    options.api_key.as_ref(),
                    resolved.api_key.as_ref(),
                    resolved.azure_key.as_ref(),
                    resolved.azure_api_key.as_ref(),
                ]),
                azure_ad_token: first_secret([
                    call.azure_ad_token.as_ref(),
                    resolved.azure_ad_token.as_ref(),
                ]),
            })
        }
        CredentialScheme::OpenAi => BranchCredentials::OpenAi(openai_credentials(plan, &resolved)),
    }
}

// the openai branch: api_base, key and organization, each through its own fallback chain
fn openai_credentials(plan: &Plan, resolved: &ResourceSdkSettings) -> OpenAiCredentials {
    let options = sdk_options(plan, None);
    let api_base = resolved.openai_base(&options);
    if !OPENAI_CHAIN.contains(&plan.slug.as_str()) {
        return OpenAiCredentials {
            api_base,
            api_key: first_secret([options.api_key.as_ref(), resolved.api_key.as_ref()]),
            organization: None,
        };
    }
    OpenAiCredentials {
        api_base,
        api_key: resolved.openai_api_key(&options).cloned(),
        organization: first_text([
            resolved.organization.as_deref(),
            resolved.openai_organization.as_deref(),
        ]),
    }
}

fn first_text<const N: usize>(candidates: [Option<&str>; N]) -> Option<String> {
    candidates
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

fn first_secret<const N: usize>(candidates: [Option<&SecretString>; N]) -> Option<SecretString> {
    candidates
        .into_iter()
        .flatten()
        .find(|value| !value.expose_secret().is_empty())
        .cloned()
}

impl From<&Settings> for ResourceSdkSettings {
    fn from(settings: &Settings) -> Self {
        Self {
            api_base: settings.api_base.clone(),
            api_version: settings.api_version.clone(),
            api_key: settings.api_key.clone(),
            openai_key: settings.openai_key.clone(),
            azure_key: settings.azure_key.clone(),
            azure_ad_token: settings.azure_ad_token.clone(),
            organization: settings.organization.clone(),
            vertex_project: None,
            vertex_location: None,
            openai_base_url: settings.openai_base_url.clone(),
            openai_api_base: settings.openai_api_base.clone(),
            openai_api_key: settings.openai_api_key.clone(),
            openai_organization: settings.openai_organization.clone(),
            azure_api_base: settings.azure_api_base.clone(),
            azure_api_version: settings.azure_api_version.clone(),
            azure_openai_api_key: settings.azure_openai_api_key.clone(),
            azure_api_key: settings.azure_api_key.clone(),
            vertexai_project: None,
            vertexai_location: None,
            vertexai_credentials: None,
        }
    }
}
