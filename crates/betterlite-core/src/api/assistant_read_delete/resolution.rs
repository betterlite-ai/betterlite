use betterlite_azure::azure_urls::AuthParams;
use betterlite_azure::endpoints::projection::LiteLlmParams;
use betterlite_openai::assistants::client::ClientOptions;
use betterlite_prompts::arguments::json::Json;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use indexmap::IndexMap;
use secrecy::SecretString;
use std::time::Duration;

use crate::api::resource_sdk_settings::live_chains::LiveChainError;
use crate::api::resource_sdk_settings::live_chains::assistant_reads::{
    AdTokenRead, AssistantReads, AzureOrder,
};
use crate::api::resource_sdk_settings::timeout::{
    FineTuningTimeout, StructuredTimeout, TimeoutError, request_timeout,
    resolve_fine_tuning_timeout,
};
use crate::api::resource_sdk_settings::{ResourceSdkRequestOptions, ResourceSdkSettings};

use super::call::AzureAssistantCall;
use super::request::{
    AssistantOperation, AssistantReadDeleteInput, AssistantTimeout, SuppliedClient,
    SuppliedClientKind,
};

// optional_params.timeout or kwargs.request_timeout or 600, where a zero or empty timeout is falsy
pub(super) fn resolve_timeout(
    input: &AssistantReadDeleteInput,
) -> Result<FineTuningTimeout, TimeoutError> {
    let timeout = input.params.timeout.as_ref();
    if let Some(AssistantTimeout::Structured(fields)) = timeout {
        let phases = StructuredTimeout {
            connect: fields.connect,
            read: fields.read,
            write: fields.write,
            pool: fields.pool,
        };
        return resolve_fine_tuning_timeout(None, &input.provider, Some(phases));
    }
    timeout.and_then(AssistantTimeout::value).map_or_else(
        || request_timeout(None, input.params.request_timeout).map(FineTuningTimeout::Seconds),
        |value| resolve_fine_tuning_timeout(Some(&value), &input.provider, None),
    )
}

// The OpenAI SDK applies one read timeout, so a structured timeout contributes its read phase.
pub(super) fn timeout_seconds(timeout: FineTuningTimeout) -> f64 {
    match timeout {
        FineTuningTimeout::Seconds(seconds) => seconds,
        FineTuningTimeout::Structured(fields) => fields.read.unwrap_or(600.0_f64),
    }
}

pub(super) fn openai(
    input: &AssistantReadDeleteInput,
    settings: &ResourceSdkSettings,
    options: &ResourceSdkRequestOptions,
    timeout: FineTuningTimeout,
) -> ClientOptions {
    ClientOptions {
        api_key: settings.openai_api_key(options).cloned(),
        // LiteLLM passes the resolved default as base_url, so this branch always names a base
        api_base: Some(settings.openai_base(options)),
        timeout: Duration::try_from_secs_f64(timeout_seconds(timeout)).ok(),
        // the SDK compares its attempt count against max_retries, so a negative value behaves as zero
        max_retries: input
            .params
            .max_retries
            .map(|retries| u32::try_from(retries.max(0)).unwrap_or(u32::MAX)),
        organization: settings.openai_organization(options).map(str::to_owned),
    }
}

// extra_body's azure_ad_token wins whenever extra_body exists; only a null extra_body reads AZURE_AD_TOKEN
fn azure_ad_token(
    extra_body: Option<&Option<IndexMap<String, Json>>>,
) -> (AdTokenRead, Option<SecretString>, IndexMap<String, Json>) {
    let body = match extra_body {
        Some(Some(body)) => body,
        Some(None) => return (AdTokenRead::FromEnvironment, None, IndexMap::new()),
        None => return (AdTokenRead::Skip, None, IndexMap::new()),
    };
    let mut remaining = body.clone();
    let token = remaining
        .shift_remove("azure_ad_token")
        .and_then(|value| match value {
            Json::Text(text) => Some(SecretString::from(text)),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        });
    (AdTokenRead::Skip, token, remaining)
}

// get_assistants' and delete_assistant's azure arm: base, version and key through get_secret, then the token
pub(super) async fn azure(
    input: &AssistantReadDeleteInput,
    settings: &ResourceSdkSettings,
    options: &ResourceSdkRequestOptions,
    secrets: &LiveSecrets,
    timeout: FineTuningTimeout,
) -> Result<AzureAssistantCall, LiveChainError> {
    let (ad_token, body_token, extra_body) = azure_ad_token(input.extra_body.as_ref());
    let reads = AssistantReads {
        order: AzureOrder::VersionThenKey,
        ad_token,
    };
    let credentials = settings
        .azure_assistant_credentials(options, secrets, reads)
        .await?;
    Ok(AzureAssistantCall {
        api_base: credentials.api_base,
        api_version: credentials.api_version,
        api_key: credentials.api_key,
        azure_ad_token: body_token.or(credentials.env_ad_token),
        // initialize_azure_sdk_client accepts the facade timeout and never forwards it
        timeout: timeout_seconds(timeout),
        max_retries: input.params.max_retries,
        params: litellm_params(input),
        extra_body,
    })
}

fn litellm_params(input: &AssistantReadDeleteInput) -> LiteLlmParams {
    LiteLlmParams {
        // litellm_params carries the top-level azure_ad_token kwarg, not extra_body's or the env's
        azure_ad_token: input.params.azure_ad_token.clone(),
        auth: AuthParams {
            tenant_id: input.params.tenant_id.clone(),
            client_id: input.params.client_id.clone(),
            client_secret: input.params.client_secret.clone(),
            azure_username: input.params.azure_username.clone(),
            azure_password: input.params.azure_password.clone(),
            azure_scope: input.params.azure_scope.clone(),
        },
        max_retries: input.params.max_retries,
        // litellm_params keeps the raw kwargs timeout, and B686 reads only a number from it
        timeout: input.params.timeout.as_ref().and_then(|raw| match raw {
            AssistantTimeout::Number(value) => Some(*value),
            AssistantTimeout::Text(text) => text.trim().parse().ok(),
            AssistantTimeout::Structured(_) => None,
        }),
    }
}

// an Azure delete drops a client of the OpenAI class, which AzureOpenAI subclasses; an async class passes
pub(super) fn supplied_client(input: &AssistantReadDeleteInput) -> Option<SuppliedClient> {
    let client = input.client.as_ref()?;
    let azure_delete = input.operation == AssistantOperation::Delete && input.provider == "azure";
    let openai_class = matches!(
        client.kind,
        SuppliedClientKind::OpenAi | SuppliedClientKind::AzureOpenAi
    );
    if azure_delete && openai_class {
        return None;
    }
    Some(client.clone())
}
