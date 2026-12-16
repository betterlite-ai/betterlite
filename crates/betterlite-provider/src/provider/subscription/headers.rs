use std::collections::BTreeSet;
use std::fmt;

use betterlite_core::api::copilot_chat::error::CopilotChatError;
use betterlite_core::api::copilot_chat::messages::CopilotMessage;
use betterlite_core::api::copilot_chat::{CopilotParts, GithubCopilotConfig};
use betterlite_core::api::copilot_embedding::EmbeddingConfig;
use betterlite_core::api::copilot_embedding::error::CopilotEmbeddingError;
use betterlite_core::api::subscription_dispatch::ChatGptLoginParts;
use betterlite_core::api::subscription_dispatch::CopilotAuthenticatorParts;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_core::shadow_requests::surfaces::environment::NoCapabilities;
use betterlite_openai::chatgpt::chat::{ChatGptConfig, ChatGptError};
use betterlite_openai::chatgpt::headers::SystemPlatformEnvironment;
use betterlite_openai::chatgpt::headers::session::{LitellmParamsInput, UuidSessionIdentity};
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::copilot::headers::copilot_default_headers;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers, OpenAiConfig, OpenAiSettings,
};
use http::HeaderMap;
use http::header::AUTHORIZATION;
use secrecy::SecretString;
use uuid::Uuid;

use crate::openai_dispatch::error::OpenAiProviderError;
use crate::openai_dispatch::headers::{chat_headers_entries, present_text};
use crate::operation::{ChatOperation, OperationError};
use crate::prepared::body::convert;
use crate::prepared::body::headers::{insert_ordered_headers, mark_sensitive, supplied_error};
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::compatible_gateway::gpt_complete_url;

use super::{Subscription, failure, provider_error};

// The URL and headers the async half resolved for the prepared call.
pub(super) struct Authenticated {
    pub(super) url: String,
    pub(super) headers: HeaderMap,
}

struct ResolvedCall {
    token: SecretString,
    base: String,
    headers: Headers,
    entries: Vec<(String, String)>,
}

// ChatGPTConfig.provider_info or main.py's Copilot stanza: the member's key, base and default headers
pub(super) async fn chat(
    member: Subscription,
    runtime: &SubscriptionRuntime,
    deployment: &Deployment,
    operation: &ChatOperation,
) -> Result<Authenticated, OperationError> {
    let request = &operation.request;
    let requested_entries = request.supplied_header_entries().map_err(supplied_error)?;
    let supplied = request.supplied_headers().map_err(supplied_error)?;
    let caller = supplied.unwrap_or_default();
    let experimental = runtime.experimental_handler;
    let (token, base, headers) = match member {
        Subscription::Chatgpt => {
            chatgpt_call(runtime, operation, member, caller, experimental).await?
        }
        Subscription::GithubCopilot => {
            let mut config = copilot_config(runtime, copilot_authenticator_parts(runtime)?);
            let supplied_base = present_text(Some(deployment.api_base.as_str()));
            let provider = config
                .provider_info(&operation.model, supplied_base, None, member.slug())
                .await
                .map_err(|source| copilot_failure(&source))?;
            let token = provider
                .api_key
                .unwrap_or_else(|| SecretString::from("None"));
            let headers =
                copilot_headers(&mut config, operation, caller, &token, experimental).await?;
            (token, provider.api_base, headers)
        }
    };
    authenticated(
        deployment,
        runtime,
        ResolvedCall {
            token,
            base,
            headers,
            entries: requested_entries,
        },
    )
}

async fn chatgpt_call(
    runtime: &SubscriptionRuntime,
    operation: &ChatOperation,
    member: Subscription,
    caller: Headers,
    experimental: bool,
) -> Result<(SecretString, String, Headers), OperationError> {
    let mut config = chatgpt_config(runtime, chatgpt_login_parts(runtime)?);
    let provider = config
        .provider_info(&operation.model, None, None, member.slug())
        .await
        .map_err(|source: ChatGptError| provider_error(source.status(), &source))?;
    let headers = if experimental {
        config.base.api_key = Some(provider.api_key.clone());
        config.base.headers = caller;
        config.validate_environment(
            &LitellmParamsInput::Absent,
            &SystemPlatformEnvironment,
            &UuidSessionIdentity,
        )
    } else {
        caller
    };
    Ok((provider.api_key, provider.api_base, headers))
}

fn chatgpt_login_parts(runtime: &SubscriptionRuntime) -> Result<ChatGptLoginParts, OperationError> {
    runtime
        .chatgpt_login()
        .map_err(|source| token_directory("ChatGPT", source))
}

fn copilot_authenticator_parts(
    runtime: &SubscriptionRuntime,
) -> Result<CopilotAuthenticatorParts, OperationError> {
    runtime
        .copilot_authenticator()
        .map_err(|source| token_directory("GitHub Copilot", source))
}

fn chatgpt_config(
    runtime: &SubscriptionRuntime,
    authenticator: ChatGptLoginParts,
) -> ChatGptConfig<ChatGptLoginParts> {
    ChatGptConfig {
        base: OpenAiConfig {
            family: ConfigFamily::Other,
            api_key: None,
            headers: Headers::new(),
            settings: OpenAiSettings::default(),
        },
        authenticator,
        header_settings: runtime.chatgpt_headers.clone(),
    }
}

fn copilot_config(
    runtime: &SubscriptionRuntime,
    authenticator: CopilotAuthenticatorParts,
) -> GithubCopilotConfig<CopilotAuthenticatorParts, NoCapabilities> {
    GithubCopilotConfig::new(
        None,
        Headers::new(),
        CopilotParts {
            credentials: authenticator,
            predicates: NoCapabilities,
            settings: runtime.copilot_chat.clone(),
            catalog: CatalogCapabilities {
                chat_models: BTreeSet::new(),
                text_models: BTreeSet::new(),
            },
        },
    )
}

async fn copilot_headers(
    config: &mut GithubCopilotConfig<CopilotAuthenticatorParts, NoCapabilities>,
    operation: &ChatOperation,
    supplied: Headers,
    token: &SecretString,
    experimental: bool,
) -> Result<Headers, OperationError> {
    if !experimental {
        let defaults = supplied
            .is_empty()
            .then(|| copilot_default_headers(token, None));
        return Ok(defaults.unwrap_or(supplied));
    }
    let messages: Vec<CopilotMessage> = convert(&operation.request.messages)?;
    config.base.api_key = Some(token.clone());
    config.base.headers = supplied;
    config
        .validate_environment(&messages, Uuid::new_v4())
        .await
        .map_err(|source| copilot_failure(&source))
}

// main.py's Copilot embedding branch: the stored key replaces the forwarded one, and the URL comes from the authenticator.
pub(super) async fn copilot_embedding(
    runtime: &SubscriptionRuntime,
    deployment: &Deployment,
    model: &str,
) -> Result<Authenticated, OperationError> {
    let authenticator = runtime
        .copilot_authenticator()
        .map_err(|source| token_directory("GitHub Copilot", source))?;
    let mut config = EmbeddingConfig {
        credentials: authenticator,
        settings: runtime.copilot_chat.clone(),
    };
    let supplied = config
        .validate_environment(Headers::new(), model)
        .await
        .map_err(|source| copilot_embedding_failure(&source))?;
    let url = config
        .get_complete_url(present_text(Some(deployment.api_base.as_str())))
        .await;
    let mut headers = header_map(&supplied).map_err(|source| {
        failure(format!(
            "a GitHub Copilot embedding header cannot be used: {source}"
        ))
    })?;
    // validate_environment builds a plain Authorization value, so mark it before a Debug can print it
    if let Some(value) = headers.get_mut(AUTHORIZATION) {
        value.set_sensitive(true);
    }
    Ok(Authenticated { url, headers })
}

// Both token stores create their directory when opened, so the message names the store that failed
fn token_directory<D>(member: &str, source: D) -> OperationError
where
    D: fmt::Display,
{
    failure(format!(
        "the {member} token directory cannot be opened: {source}"
    ))
}

fn authenticated(
    deployment: &Deployment,
    runtime: &SubscriptionRuntime,
    call: ResolvedCall,
) -> Result<Authenticated, OperationError> {
    let mut resolved = deployment.clone();
    resolved.api_key = Some(call.token);
    resolved.authorization = None;
    let mut headers = if runtime.experimental_handler {
        let ordered: Vec<(String, String)> = call
            .headers
            .iter()
            .filter(|(name, _value)| !call.entries.iter().any(|(present, _)| present == *name))
            .map(|(name, value)| (name.clone(), value.clone()))
            .chain(call.entries.iter().map(|(name, fallback)| {
                let value = call.headers.get(name).unwrap_or(fallback);
                (name.clone(), value.clone())
            }))
            .collect();
        let mut validated = HeaderMap::new();
        insert_ordered_headers(&mut validated, &ordered)?;
        validated
    } else {
        let entries: Vec<(String, String)> = if call.entries.is_empty() {
            call.headers.clone().into_iter().collect()
        } else {
            call.entries
        };
        chat_headers_entries(&resolved, &entries, false).map_err(openai_failure)?
    };
    mark_sensitive(&mut headers);
    Ok(Authenticated {
        url: complete_url(runtime, &call.base),
        headers,
    })
}

// BaseConfig.get_complete_url hands the base back as it came; only the OpenAI SDK path appends the endpoint
fn complete_url(runtime: &SubscriptionRuntime, base: &str) -> String {
    if runtime.experimental_handler {
        return base.to_owned();
    }
    gpt_complete_url(Some(base))
}

pub(super) fn copilot_failure(error: &CopilotChatError) -> OperationError {
    if let Some(status) = error.status() {
        return provider_error(status, error);
    }
    failure(error.to_string())
}

pub(super) fn copilot_embedding_failure(error: &CopilotEmbeddingError) -> OperationError {
    if let Some(status) = error.status() {
        return provider_error(status, error);
    }
    failure(error.to_string())
}

fn openai_failure(error: OpenAiProviderError) -> OperationError {
    let message = error.to_string();
    match error {
        OpenAiProviderError::Operation(source) => source,
        OpenAiProviderError::UnsupportedOperation
        | OpenAiProviderError::Deployment(_)
        | OpenAiProviderError::Text(_)
        | OpenAiProviderError::Reply { .. }
        | OpenAiProviderError::FieldType { .. } => failure(message),
    }
}
