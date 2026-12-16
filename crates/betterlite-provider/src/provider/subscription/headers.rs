use std::borrow::Cow;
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
use betterlite_openai::chatgpt::chat::{Authenticator, ChatGptConfig, ChatGptError};
use betterlite_openai::chatgpt::headers::SystemPlatformEnvironment;
use betterlite_openai::chatgpt::headers::session::{LitellmParamsInput, UuidSessionIdentity};
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::copilot::headers::copilot_default_headers;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers, OpenAiConfig, OpenAiSettings,
};
use betterlite_openai::request::HeaderEntries;
use http::HeaderMap;
use http::header::AUTHORIZATION;
use secrecy::SecretString;
use uuid::Uuid;

use crate::openai_dispatch::headers::present_text;
use crate::operation::{ChatOperation, OperationError};
use crate::prepared::body::{
    convert,
    headers::{
        HeaderSource, OrderedHeaders, deployment_source_headers, insert_sources, merged_sources,
        supplied_error,
    },
};
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::compatible_gateway::gpt_complete_url;

use super::{Subscription, failure, provider_error};

// The URL and headers the async half resolved for the prepared call.
pub(super) struct Authenticated {
    pub(super) url: String,
    pub(super) headers: HeaderMap,
}

// ChatGPTConfig.provider_info or main.py's Copilot stanza: the member's key, base and default headers
pub(super) async fn chat(
    member: Subscription,
    runtime: &SubscriptionRuntime,
    deployment: &Deployment,
    operation: &ChatOperation,
) -> Result<Authenticated, OperationError> {
    let request = &operation.request;
    let extra = request.supplied_header_entries().map_err(supplied_error)?;
    match member {
        Subscription::Chatgpt => {
            chatgpt_authenticated(runtime, deployment, operation, &extra).await
        }
        Subscription::GithubCopilot => {
            copilot_authenticated(runtime, deployment, operation, &extra).await
        }
    }
}

async fn chatgpt_authenticated(
    runtime: &SubscriptionRuntime,
    deployment: &Deployment,
    operation: &ChatOperation,
    extra: &HeaderEntries,
) -> Result<Authenticated, OperationError> {
    let login = chatgpt_login_parts(runtime)?;
    let mut config = chatgpt_config(runtime, login);
    let provider = config
        .provider_info(&operation.model, None, None, "chatgpt")
        .await
        .map_err(|source: ChatGptError| provider_error(source.status(), &source))?;
    // only the experimental handler calls validate_environment in LiteLLM, so the defaults ride its headers alone
    let supplied = if runtime.experimental_handler {
        chatgpt_defaults(&mut config, provider.api_key.clone(), extra)
    } else {
        merged_sources(Headers::new(), extra)
    };
    let token = provider.api_key;
    authenticated(deployment, runtime, token, supplied, &provider.api_base)
}

async fn copilot_authenticated(
    runtime: &SubscriptionRuntime,
    deployment: &Deployment,
    operation: &ChatOperation,
    extra: &HeaderEntries,
) -> Result<Authenticated, OperationError> {
    let authenticator = copilot_authenticator_parts(runtime)?;
    let mut config = copilot_config(runtime, authenticator);
    let supplied_base = present_text(Some(deployment.api_base.as_str()));
    let provider = config
        .provider_info(&operation.model, supplied_base, None, "github_copilot")
        .await
        .map_err(|source| copilot_failure(&source))?;
    // the authenticator's get_api_key never raises, and the "None" text is the credential it hands on
    let token = provider
        .api_key
        .unwrap_or_else(|| SecretString::from("None"));
    let experimental = runtime.experimental_handler;
    let supplied = copilot_validated(&mut config, operation, &token, extra, experimental).await?;
    authenticated(deployment, runtime, token, supplied, &provider.api_base)
}

// Both token stores create their directory when opened, so a failure names the store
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

// ChatGPTConfig.validate_environment: the defaults with the account id and session id, under the caller's headers.
fn chatgpt_defaults<'extra, A: Authenticator>(
    config: &mut ChatGptConfig<A>,
    token: SecretString,
    extra: &'extra HeaderEntries,
) -> OrderedHeaders<'extra> {
    config.base.api_key = Some(token);
    let defaults = config.validate_environment(
        &LitellmParamsInput::Absent,
        &SystemPlatformEnvironment,
        &UuidSessionIdentity,
    );
    merged_sources(defaults, extra)
}

// provider_info reads neither the catalog nor the predicates; prepare mapped the body with the request's catalog.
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

// the experimental handler calls validate_environment, which adds the initiator and vision headers
async fn copilot_validated<'extra>(
    config: &mut GithubCopilotConfig<CopilotAuthenticatorParts, NoCapabilities>,
    operation: &ChatOperation,
    token: &SecretString,
    extra: &'extra HeaderEntries,
    experimental: bool,
) -> Result<OrderedHeaders<'extra>, OperationError> {
    if !experimental {
        if extra.is_empty() {
            return Ok(merged_sources(copilot_default_headers(token, None), extra));
        }
        return Ok(merged_sources(Headers::new(), extra));
    }
    let messages: Vec<CopilotMessage> = convert(&operation.request.messages)?;
    config.base.api_key = Some(token.clone());
    let mut defaults = config
        .validate_environment(&messages, Uuid::new_v4())
        .await
        .map_err(|source| copilot_failure(&source))?;
    // Copilot computes role and vision after the caller overrides its defaults.
    let initiator = defaults.remove("X-Initiator");
    let vision = defaults.remove("Copilot-Vision-Request");
    let mut ordered = merged_sources(defaults, extra);
    if let Some(value) = initiator {
        ordered.insert(
            String::from("X-Initiator"),
            HeaderSource::Text(Cow::Owned(value)),
        );
    }
    if let Some(value) = vision {
        ordered.insert(
            String::from("Copilot-Vision-Request"),
            HeaderSource::Text(Cow::Owned(value)),
        );
    }
    Ok(ordered)
}

// main.py's Copilot embedding branch: the stored key replaces the forwarded one, and the URL comes from the authenticator.
pub(super) async fn copilot_embedding(
    runtime: &SubscriptionRuntime,
    deployment: &Deployment,
    model: &str,
) -> Result<Authenticated, OperationError> {
    let mut config = EmbeddingConfig {
        credentials: copilot_authenticator_parts(runtime)?,
        settings: runtime.copilot_chat.clone(),
    };
    let supplied = match config.validate_environment(Headers::new(), model).await {
        Ok(supplied) => supplied,
        Err(source) => return Err(copilot_embedding_failure(&source)),
    };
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
    token: SecretString,
    supplied: OrderedHeaders<'_>,
    base: &str,
) -> Result<Authenticated, OperationError> {
    let mut resolved = deployment.clone();
    resolved.api_key = Some(token);
    resolved.authorization = None;
    let headers = if runtime.experimental_handler {
        let mut validated = HeaderMap::new();
        insert_sources(&mut validated, supplied)?;
        validated
    } else {
        deployment_source_headers(&resolved, supplied, false, None)?
    };
    Ok(Authenticated {
        url: complete_url(runtime, base),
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
