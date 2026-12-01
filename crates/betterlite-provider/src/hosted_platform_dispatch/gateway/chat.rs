use std::collections::BTreeMap;
use std::io::Error as IoError;

use betterlite_openai::chat::{ChatMessage, ChatRequest};
use betterlite_openai::chat_content::RefuseDownloads;
use betterlite_openai::cloudflare_chat;
use betterlite_openai::fireworks_ai_chat::auth::{FireworksChatEnv, validate_environment};
use betterlite_openai::fireworks_ai_chat::error::FireworksChatError;
use betterlite_openai::fireworks_ai_chat::request::{RequestInput, transform_request};
use betterlite_openai::fireworks_ai_common::SessionParams;
use betterlite_openai::groq_chat::error::GroqChatError;
use betterlite_openai::groq_chat::messages::{MessageTransform, transform_messages};
use betterlite_openai::openai_base_config::{CatalogCapabilities, Object};
use betterlite_openai::together_ai_chat::TogetherAiChatConfig;
use betterlite_prompts::arguments::json::Json;
use http::HeaderMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Error as JsonError;
use url::Url;

use crate::hosted_platform_dispatch::call::CompletionCall;
use crate::hosted_platform_dispatch::context::first_secret;
use crate::hosted_platform_dispatch::logging;
use crate::operation::{ChatOperation, OperationError};
use crate::prepared::body::{authorization_value, header_value};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::regional_host_dispatch::compatible_gateway::{
    flatten_extra, gpt_complete_url, openai_body,
};
use crate::transform_retry::TransformRetry;

use super::chat_call::{self, dispatch_error};
use super::params;
use super::{HostedAnswer, HostedPlatform, HostedPlatformPrepared, runtime_for};

// base_llm_http_handler's order on the call B8310's arm resolved: validate_environment, the URL, the body.
pub(super) fn prepare(
    platform: HostedPlatform,
    operation: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    stream: bool,
) -> Result<PreparedRequest, OperationError> {
    let runtime = runtime_for(platform, deployment)?;
    let optional = params::optional_params(
        platform,
        &operation.request,
        deployment,
        catalog,
        &runtime.hosted,
    )?;
    let messages = logging::convert(&operation.request.messages).map_err(dispatch_error)?;
    let call =
        chat_call::completion_call(platform, deployment, runtime, &optional, &messages, stream)?;
    let key = match platform {
        // _complete_fireworks_ai and _complete_together_ai pass no key of their own, so litellm.api_key is next
        HostedPlatform::FireworksAi | HostedPlatform::TogetherAi => {
            first_secret([call.api_key.as_ref(), runtime.hosted.keys.api_key.as_ref()])
        }
        HostedPlatform::Groq
        | HostedPlatform::Cloudflare
        | HostedPlatform::Perplexity
        | HostedPlatform::NvidiaNim => call.api_key.clone(),
    }
    .ok_or(OperationError::MissingApiKey)?;
    let headers = headers(platform, &call, &key)?;
    let url = url(platform, &call)?;
    let body = request_body(
        platform,
        deployment,
        &operation.request,
        &call.optional_params,
        stream,
    )?;
    let tools = match body.get("tools") {
        Some(Json::Null) | None => None,
        Some(tools) => Some(tools.clone()),
    };
    let encoded = serde_json::to_vec(&body).map_err(|source| OperationError::Encode { source })?;
    let chat = PreparedChat {
        http: PreparedHttp {
            method: http::Method::POST,
            url,
            headers,
            body: encoded,
            deadline: deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: operation.request.model.clone(),
    };
    Ok(PreparedRequest::HostedPlatform(HostedPlatformPrepared {
        chat,
        platform,
        model: deployment.model.clone(),
        stream,
        answer: HostedAnswer::Chat {
            request: operation.request.clone(),
            tools,
        },
        experimental_handler: runtime.hosted.experimental_handler,
    }))
}

// validate_environment for the headers, a Bearer key for Together, Groq, Perplexity and NVIDIA.
fn headers(
    platform: HostedPlatform,
    call: &CompletionCall,
    key: &SecretString,
) -> Result<HeaderMap, OperationError> {
    let wire = match platform {
        HostedPlatform::FireworksAi => {
            let session = SessionParams::default();
            let env = FireworksChatEnv::default();
            validate_environment(
                Some(key),
                &call.headers.clone().unwrap_or_default(),
                &session,
                &env,
            )
            .map_err(|_error| OperationError::MissingApiKey)?
        }
        HostedPlatform::Cloudflare => cloudflare_chat::validate_environment(
            call.headers.clone().unwrap_or_default(),
            Some(key),
        )
        .map_err(|_error| OperationError::MissingApiKey)?,
        HostedPlatform::TogetherAi
        | HostedPlatform::Groq
        | HostedPlatform::Perplexity
        | HostedPlatform::NvidiaNim => {
            let mut wire = call.headers.clone().unwrap_or_default();
            wire.insert(
                String::from("Authorization"),
                format!("Bearer {}", key.expose_secret()),
            );
            if !wire.contains_key("Content-Type") && !wire.contains_key("content-type") {
                wire.insert(
                    String::from("Content-Type"),
                    String::from("application/json"),
                );
            }
            wire
        }
    };
    let mut headers = HeaderMap::new();
    for (name, value) in &wire {
        let header = http::HeaderName::try_from(name.as_str()).map_err(|source| {
            OperationError::InvalidHeader {
                name: name.clone(),
                source,
            }
        })?;
        let value = if name.eq_ignore_ascii_case("authorization") {
            authorization_value(value)?
        } else {
            header_value(value, name)?
        };
        headers.insert(header, value);
    }
    Ok(headers)
}

fn url(platform: HostedPlatform, call: &CompletionCall) -> Result<Url, OperationError> {
    let text = match platform {
        // the cloudflare arm already built the account URL
        HostedPlatform::Cloudflare => call.api_base.clone().unwrap_or_default(),
        HostedPlatform::FireworksAi
        | HostedPlatform::TogetherAi
        | HostedPlatform::Groq
        | HostedPlatform::Perplexity
        | HostedPlatform::NvidiaNim => {
            gpt_complete_url(call.api_base.as_deref().or_else(|| platform.default_base()))
        }
    };
    Url::parse(&text).map_err(|source| OperationError::Encode {
        source: JsonError::io(IoError::other(format!(
            "the {platform:?} chat url {text} cannot be read: {source}"
        ))),
    })
}

fn request_body(
    platform: HostedPlatform,
    deployment: &Deployment,
    request: &ChatRequest,
    optional: &Object,
    stream: bool,
) -> Result<Object, OperationError> {
    let mut body = match platform {
        // Fireworks fills stream_options inside its own transform, so the flag goes in before it runs
        HostedPlatform::FireworksAi => {
            let mut params = optional.clone();
            if stream {
                params.insert(String::from("stream"), Json::Bool(true));
            }
            let environment = BTreeMap::new();
            let catalog = betterlite_models::fireworks_catalog_metadata::Catalog::new();
            transform_request(&RequestInput {
                model: &deployment.model,
                messages: &request.messages,
                optional_params: &params,
                catalog: &catalog,
                environment: &environment,
                downloads: &RefuseDownloads,
            })
            .map_err(fireworks_error)?
        }
        HostedPlatform::TogetherAi
        | HostedPlatform::Groq
        | HostedPlatform::Cloudflare
        | HostedPlatform::Perplexity
        | HostedPlatform::NvidiaNim => {
            let messages = transformed_messages(platform, deployment, request)?;
            let mut body = openai_body(
                &deployment.model,
                &messages,
                optional,
                platform.slug(),
                &deployment.api_base,
            )?;
            if stream {
                body.insert(String::from("stream"), Json::Bool(true));
            }
            body
        }
    };
    // the OpenAI client merges extra_body into the request last, so its keys land at the top level
    flatten_extra(&mut body)?;
    Ok(body)
}

fn transformed_messages(
    platform: HostedPlatform,
    deployment: &Deployment,
    request: &ChatRequest,
) -> Result<Vec<ChatMessage>, OperationError> {
    match platform {
        HostedPlatform::Groq => {
            let environment = BTreeMap::new();
            transform_messages(&MessageTransform {
                model: &deployment.model,
                messages: &request.messages,
                environment: &environment,
                downloads: &RefuseDownloads,
            })
            .map_err(groq_error)
        }
        HostedPlatform::TogetherAi => {
            let mut messages = request.messages.clone();
            TogetherAiChatConfig::strip_internal_fields(&mut messages);
            Ok(messages)
        }
        HostedPlatform::FireworksAi
        | HostedPlatform::Cloudflare
        | HostedPlatform::Perplexity
        | HostedPlatform::NvidiaNim => Ok(request.messages.clone()),
    }
}

fn fireworks_error(error: FireworksChatError) -> OperationError {
    params::provider_error(error.status_code().unwrap_or(500), error.to_string())
}

fn groq_error(error: GroqChatError) -> OperationError {
    params::provider_error(error.status_code(), error.to_string())
}
