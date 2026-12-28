use betterlite_azure::azure_assistant_definitions::operations::ClientRequest;
use betterlite_azure::credentials::source::CredentialSources;
use betterlite_azure::endpoints::projection::{LiteLlmParams, SessionKind};
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::azure_endpoints;
use secrecy::SecretString;

use crate::api::resource_sdk_settings::ResourceSdkSettings;
use crate::api::resource_sdk_settings::live_chains::LiveChainError;
use crate::api::resource_sdk_settings::live_chains::assistant_reads::{
    AdTokenRead, AssistantReads, AzureOrder,
};

use crate::api::assistant_records::call::{AssistantCreateCall, AzureCreateCall};
use crate::api::assistant_records::{AssistantCreateInput, ClientClass};

use super::{CallRequest, Prepared, seconds};

// create_assistants' azure arm reads base, version and key through get_secret, then the token extra_body asks for
pub(super) async fn azure_call(
    request: &CallRequest<'_>,
    parts: Prepared,
    resolved: &ResourceSdkSettings,
) -> Result<AssistantCreateCall, LiveChainError> {
    let (ad_token, body_token) = azure_ad_token(request.input);
    let reads = AssistantReads {
        order: AzureOrder::VersionThenKey,
        ad_token,
    };
    let credentials = resolved
        .azure_assistant_credentials(&parts.options, request.secrets, reads)
        .await?;
    Ok(AssistantCreateCall::Azure(Box::new(AzureCreateCall {
        create: parts.create,
        api_base: credentials.api_base,
        api_key: credentials.api_key,
        api_version: credentials.api_version,
        azure_ad_token: body_token.or(credentials.env_ad_token),
        timeout: request.timeout,
        max_retries: request.input.max_retries,
        client: effective_client(request.input.client),
        is_async: request.is_async,
        litellm_params: parts.litellm,
    })))
}

// The façade's own token, timeout and retries stay beside the B176 params, as get_litellm_params split them.
pub(in crate::api::assistant_records) fn azure_request<'settings>(
    settings: &'settings azure_endpoints::Settings,
    environment: &'settings (dyn EnvironmentLookup + Sync),
    sources: &'settings (dyn CredentialSources + Sync),
    call: &AzureCreateCall,
) -> ClientRequest<'settings> {
    ClientRequest {
        params: LiteLlmParams {
            azure_ad_token: call.litellm_params.azure_ad_token.clone(),
            auth: call.litellm_params.auth.clone(),
            max_retries: call.litellm_params.max_retries,
            timeout: call.litellm_params.timeout,
        },
        provider: None,
        api_key: call.api_key.clone(),
        api_base: call.api_base.clone(),
        api_version: call.api_version.clone(),
        azure_ad_token: call.azure_ad_token.clone(),
        timeout: seconds(call.timeout),
        max_retries: call.max_retries,
        refresh_enabled: false,
        session: SessionKind::Dedicated,
        settings,
        environment,
        sources,
    }
}

// Only an explicit null extra_body reads AZURE_AD_TOKEN; a mapping hands over its own token, an absent one none.
fn azure_ad_token(input: &AssistantCreateInput) -> (AdTokenRead, Option<SecretString>) {
    match &input.extra_body {
        Some(None) => (AdTokenRead::FromEnvironment, None),
        Some(Some(body)) => (
            AdTokenRead::Skip,
            body.get("azure_ad_token").cloned().map(SecretString::from),
        ),
        None => (AdTokenRead::Skip, None),
    }
}

// isinstance(client, OpenAI) also matches AzureOpenAI; AsyncOpenAI sits outside that hierarchy.
const fn effective_client(client: Option<ClientClass>) -> Option<ClientClass> {
    match client {
        Some(ClientClass::OpenAi | ClientClass::AzureOpenAi) | None => None,
        Some(other) => Some(other),
    }
}
