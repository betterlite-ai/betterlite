use crate::prepared::body::headers::CallerHeaders as _;
use std::collections::BTreeMap;
use std::io::Error as IoError;

use betterlite_models::fireworks_catalog_metadata::Catalog as FireworksCatalog;
use betterlite_openai::chat::{ChatMessage, ChatRequest};
use betterlite_openai::chat_content::RefuseDownloads;
use betterlite_openai::fireworks_ai_chat::request::{RequestInput, transform_request};
use betterlite_openai::groq_chat::messages::{MessageTransform, transform_messages};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::together_ai_chat::TogetherAiChatConfig;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::message_content::Message;
use http::HeaderMap;
use serde_json::Error as JsonError;
use url::Url;

use crate::hosted_platform_dispatch::call::CompletionCall;
use crate::hosted_platform_dispatch::logging;
use crate::operation::{ChatOperation, OperationError};
use crate::prepared::body::headers::{supplied_error, url_authorization};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::regional_host_dispatch::compatible_gateway::{
    flatten_extra, gpt_complete_url, openai_body,
};
use crate::transform_retry::TransformRetry;

use super::chat_call::{self, dispatch_error};
use super::chat_headers::headers;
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
    let call = resolve_call(platform, operation, deployment, catalog, stream)?;
    let mut headers = headers(platform, &call, &runtime.hosted, &operation.request)?;
    url_authorization(&mut headers, deployment)?;
    let url = url(platform, &call)?;
    let mut body = match platform {
        // Fireworks fills stream_options inside its own transform, which reads the flag from the parameters
        HostedPlatform::FireworksAi => {
            fireworks_body(deployment, &operation.request, &call.optional_params)?
        }
        HostedPlatform::TogetherAi
        | HostedPlatform::Groq
        | HostedPlatform::Cloudflare
        | HostedPlatform::Perplexity
        | HostedPlatform::NvidiaNim => request_body(platform, deployment, operation, &call)?,
    };
    // the OpenAI client merges extra_body into the request last, so its keys land at the top level
    flatten_extra(&mut body)?;
    let tools = match body.get("tools") {
        Some(Json::Null) | None => None,
        Some(tools) => Some(tools.clone()),
    };
    let chat = prepared_chat(&operation.request, deployment, url, headers, &body)?;
    Ok(PreparedRequest::HostedPlatform(Box::new(
        HostedPlatformPrepared {
            chat,
            platform,
            model: deployment.model.clone(),
            stream,
            answer: HostedAnswer::Chat {
                request: Box::new(operation.request.clone()),
                tools,
            },
            experimental_handler: runtime.hosted.experimental_handler,
        },
    )))
}

fn url(platform: HostedPlatform, call: &CompletionCall) -> Result<Url, OperationError> {
    let text = match platform {
        // the cloudflare arm already built the account URL
        HostedPlatform::Cloudflare => call.api_base.clone().unwrap_or_default(),
        HostedPlatform::FireworksAi
        | HostedPlatform::TogetherAi
        | HostedPlatform::Groq
        | HostedPlatform::Perplexity
        | HostedPlatform::NvidiaNim => gpt_complete_url(
            call.api_base
                .as_deref()
                .or_else(|| platform.endpoint().base),
        ),
    };
    Url::parse(&text).map_err(|source| OperationError::Encode {
        source: JsonError::io(IoError::other(format!(
            "the {platform:?} chat url {text} cannot be read: {source}"
        ))),
    })
}

// base_llm_http_handler's OpenAI body for the five platforms whose client does not rewrite the request.
fn request_body(
    platform: HostedPlatform,
    deployment: &Deployment,
    operation: &ChatOperation,
    call: &CompletionCall,
) -> Result<Object, OperationError> {
    let messages = transformed_messages(platform, deployment, &operation.request)?;
    openai_body(
        &deployment.model,
        &messages,
        &call.optional_params,
        platform.endpoint().slug,
        &deployment.api_base,
    )
}

// FireworksChatConfig.transform_request, which reads the cost map and the model's catalog entry.
fn fireworks_body(
    deployment: &Deployment,
    request: &ChatRequest,
    optional: &Object,
) -> Result<Object, OperationError> {
    let environment = BTreeMap::new();
    let fireworks_catalog = FireworksCatalog::new();
    transform_request(&RequestInput {
        model: &deployment.model,
        messages: &request.messages,
        optional_params: optional,
        catalog: &fireworks_catalog,
        environment: &environment,
        downloads: &RefuseDownloads,
    })
    .map_err(|error| params::provider_error(error.status_code().unwrap_or(500), error.to_string()))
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
            .map_err(|error| params::provider_error(error.status_code(), error.to_string()))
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

fn resolve_call(
    platform: HostedPlatform,
    operation: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    stream: bool,
) -> Result<CompletionCall, OperationError> {
    let runtime = runtime_for(platform, deployment)?;
    let snapshot = runtime.model_cost.load();
    let models = if snapshot.catalog.entries.is_empty() {
        &runtime.hosted.catalog
    } else {
        &snapshot.catalog
    };
    let optional = params::optional_params(
        platform,
        &operation.request,
        params::Context {
            catalog,
            hosted: &runtime.hosted,
            models,
            deployment,
        },
    )?;
    let messages: Vec<Message> =
        logging::convert(&operation.request.messages).map_err(dispatch_error)?;
    let request_headers = operation.request.caller_headers();
    let headers = request_headers.map_err(supplied_error)?;
    chat_call::completion_call(
        platform,
        deployment,
        runtime,
        chat_call::Input {
            models,
            optional: &optional,
            messages: &messages,
            headers: headers.as_ref(),
            stream,
        },
    )
}

fn prepared_chat(
    request: &ChatRequest,
    deployment: &Deployment,
    url: Url,
    headers: HeaderMap,
    body: &Object,
) -> Result<PreparedChat, OperationError> {
    let encoded = serde_json::to_vec(body).map_err(|source| OperationError::Encode { source })?;
    Ok(PreparedChat {
        http: PreparedHttp {
            method: http::Method::POST,
            url,
            headers,
            body: encoded,
            deadline: deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: request.model.clone(),
    })
}
