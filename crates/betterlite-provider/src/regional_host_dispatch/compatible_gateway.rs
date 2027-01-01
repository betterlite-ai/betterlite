use betterlite_openai::completion_chat_bridge::overrides;
use betterlite_openai::request::HeaderEntries;
use std::collections::BTreeMap;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::chat::{ChatMessage, ChatRequest};
use betterlite_openai::chat_content::{ChatContent, ChatContentError, Mode, RefuseDownloads};
use betterlite_openai::dashscope_chat::TransformInput;
use betterlite_openai::dashscope_family::{self, DashscopeFamily};
use betterlite_openai::modelscope_chat;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Object as OpenAiObject};
use betterlite_openai::tencent_chat;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::message_content::Message;
use http::{HeaderMap, Method};
use url::Url;

use crate::operation::{ChatCompletion, ChatOperation, OperationError, OperationResult};
use crate::prepared::body::{
    self,
    headers::{CallerHeaders as _, compatible_headers, supplied_error},
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::regional_host_dispatch::logging as regional_logging;
use crate::transform_retry::TransformRetry;

use self::params::{mapped, merge_extra, reasoning_flags, supported_names};
use super::gateway::{
    Call, CompatibleCall, Regional, RegionalPrepared, RegionalRequest, dispatch_error,
    empty_family_env, failure, provider_error, unavailable,
};

pub(crate) mod params;
mod tests;

// _complete_custom_openai: get_llm_provider's base and key, then the provider's own OpenAI chat body.
pub(super) fn prepare(
    regional: Regional,
    operation: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    stream: bool,
) -> Result<PreparedRequest, OperationError> {
    // the runtime carries litellm.api_key, so a deployment without it keeps the slug's 501
    if deployment.regional.is_none() {
        return Err(unavailable(regional));
    }
    let messages: Vec<Message> =
        regional_logging::convert(&operation.request.messages).map_err(dispatch_error)?;
    let body = compatible_body(regional, &operation.request, deployment, catalog, stream)?;
    let url = complete_url(regional, deployment)?;
    let request = &operation.request;
    let entries = request.caller_entries().map_err(supplied_error)?;
    let headers = authorization(deployment, &entries)?;
    let parsed = Url::parse(&url).map_err(|source| {
        failure(format!(
            "the compatible chat url {url} cannot be read: {source}"
        ))
    })?;
    let encoded = serde_json::to_vec(&body).map_err(|source| OperationError::Encode { source })?;
    let chat = PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url: parsed,
            headers,
            body: encoded,
            deadline: deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: operation.request.model.as_deref().map(str::to_owned),
    };
    Ok(PreparedRequest::Regional(RegionalPrepared {
        call: Call::Compatible(Box::new(CompatibleCall {
            chat,
            model: deployment.model.clone(),
            messages,
        })),
        request: RegionalRequest::Chat(Box::new(operation.request.clone())),
        stream,
    }))
}

// The request's standard names and provider fields after the OpenAI parameter policy, which the hosted gateway runs with its own allowlist.
pub(crate) struct StandardParameters {
    pub standard: OpenAiObject,
    pub provider_fields: Object,
    pub allowed_openai_params: Vec<String>,
    pub additional_drop_params: Vec<String>,
    pub call_drop: bool,
}

pub(crate) fn standard_parameters(
    request: &ChatRequest,
    deployment: &Deployment,
    supported: &[&'static str],
) -> Result<StandardParameters, OperationError> {
    let mut fields = body::chat_request_fields(request)?;
    let extra = fields.params.shift_remove("extra_body");
    let (policy, call_drop) = body::parameter_policy(&fields.params, deployment)?;
    let mapping =
        body::listed_parameters(&fields.params, supported, &deployment.model, deployment)?;
    let mut provider_fields = overrides::provider_fields(extra, &policy)
        .map_err(|source| OperationError::Parameters { source })?;
    provider_fields.extend(mapping.provider_fields);
    Ok(StandardParameters {
        standard: body::convert(mapping.standard)?,
        provider_fields: body::convert(provider_fields)?,
        allowed_openai_params: policy.allowed_openai_params,
        additional_drop_params: policy.additional_drop_params,
        call_drop,
    })
}

// The body the arm posts: the widened parameters, the provider's own transform and the handler's stream flag.
fn compatible_body(
    regional: Regional,
    request: &ChatRequest,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    stream: bool,
) -> Result<Object, OperationError> {
    let mut chat_messages = request.messages.clone();
    if matches!(regional, Regional::Modelscope) {
        modelscope_chat::flatten_messages(&mut chat_messages)
            .map_err(|error| failure(error.to_string()))?;
    }
    let reasons = reasoning_flags(deployment, &deployment.model).supports_reasoning;
    let supported = supported_names(regional, &deployment.model, catalog, reasons)?;
    let listed = standard_parameters(request, deployment, &supported)?;
    let mut optional = mapped(regional, &listed.standard, deployment, catalog)?;
    merge_extra(&mut optional, listed.provider_fields)?;
    body::drop_nested_paths(&mut optional, &listed.additional_drop_params)?;
    let mut body = transform(
        regional,
        &deployment.model,
        &chat_messages,
        &optional,
        deployment,
    )?;
    // the handler sets the stream flag after the transform built the body, and the client adds it to none of the body's keys
    if stream {
        body.insert(String::from("stream"), Json::Bool(true));
    }
    flatten_extra(&mut body)?;
    Ok(body)
}

// The OpenAI client merges extra_body into the request last, so its keys land at the top level over the body's.
pub(crate) fn flatten_extra(body: &mut Object) -> Result<(), OperationError> {
    let Some(extra) = body.shift_remove("extra_body") else {
        return Ok(());
    };
    let Json::Object(entries) = extra else {
        return Err(failure(String::from(
            "the extra_body parameter is not an object",
        )));
    };
    for (name, value) in entries {
        body.insert(name, value);
    }
    Ok(())
}

// The OpenAI chat body every compatible host builds: the provider's slug, the widened parameters, the deployment base.
pub(crate) fn openai_body(
    model: &str,
    messages: &[ChatMessage],
    optional: &Object,
    provider: &str,
    api_base: &str,
) -> Result<Object, OperationError> {
    let environment: BTreeMap<String, String> = BTreeMap::new();
    ChatContent {
        model,
        messages,
        optional_params: optional,
        provider: Some(provider),
        api_base: Some(api_base),
        global_api_base: None,
        openai_system_messages_first: false,
        environment: &environment,
        downloads: &RefuseDownloads,
    }
    .transform(Mode::Sync)
    .map_err(|error| content_error(&error))?
    .to_body()
    .map_err(|error| content_error(&error))
}

fn transform(
    regional: Regional,
    model: &str,
    messages: &[ChatMessage],
    optional: &Object,
    deployment: &Deployment,
) -> Result<Object, OperationError> {
    match regional {
        Regional::Dashscope | Regional::Qwencloud | Regional::QwenAiPlatform => {
            let brand = family(regional).ok_or_else(|| unavailable(regional))?;
            let environment: BTreeMap<String, String> = BTreeMap::new();
            let config = dashscope_family::chat_config(brand, &empty_family_env());
            config
                .transform_request(
                    &TransformInput {
                        model,
                        messages,
                        optional_params: optional,
                        environment: &environment,
                        downloads: &RefuseDownloads,
                    },
                    Mode::Sync,
                )
                .map_err(|error| content_error(&error))
        }
        Regional::Ai21Chat | Regional::Modelscope | Regional::Tencent | Regional::Volcengine => {
            openai_body(
                model,
                messages,
                optional,
                regional.slug(),
                &deployment.api_base,
            )
        }
        Regional::Gigachat | Regional::Minimax | Regional::NlpCloud => Err(unavailable(regional)),
    }
}

const fn family(regional: Regional) -> Option<DashscopeFamily> {
    match regional {
        Regional::Dashscope => Some(DashscopeFamily::Dashscope),
        Regional::Qwencloud => Some(DashscopeFamily::QwenCloud),
        Regional::QwenAiPlatform => Some(DashscopeFamily::QwenAiPlatform),
        Regional::Gigachat
        | Regional::Minimax
        | Regional::NlpCloud
        | Regional::Ai21Chat
        | Regional::Modelscope
        | Regional::Tencent
        | Regional::Volcengine => None,
    }
}

fn complete_url(regional: Regional, deployment: &Deployment) -> Result<String, OperationError> {
    let base = Some(deployment.api_base.as_str()).filter(|value| !value.is_empty());
    match regional {
        Regional::Dashscope | Regional::Qwencloud | Regional::QwenAiPlatform => {
            let brand = family(regional).ok_or_else(|| unavailable(regional))?;
            Ok(dashscope_family::chat_config(brand, &empty_family_env()).complete_url(base))
        }
        Regional::Modelscope => Ok(modelscope_chat::complete_url(base)),
        Regional::Tencent => Ok(tencent_chat::complete_url(base)),
        Regional::Ai21Chat | Regional::Volcengine => Ok(gpt_complete_url(base)),
        Regional::Gigachat | Regional::Minimax | Regional::NlpCloud => Err(unavailable(regional)),
    }
}

// OpenAIGPTConfig.get_complete_url: the base keeps no trailing slash, and one already ending in the path stays whole.
pub(crate) fn gpt_complete_url(api_base: Option<&str>) -> String {
    let base = api_base.unwrap_or_default().trim_end_matches('/');
    if base.contains("chat/completions") {
        return base.to_owned();
    }
    format!("{base}/chat/completions")
}

// The arm's key is the deployment's, else litellm.api_key; the OpenAI key and organization never reach these hosts.
fn authorization(
    deployment: &Deployment,
    entries: &HeaderEntries,
) -> Result<HeaderMap, OperationError> {
    let litellm_key = deployment
        .regional
        .as_deref()
        .and_then(|runtime| runtime.keys.api_key.as_ref());
    let key = deployment.api_key.as_ref().or(litellm_key);
    compatible_headers(key, entries, deployment)
}

// The OpenAI handler's transform_response: the reply's choices and usage, named for the model the client asked for.
pub(super) fn decode(
    call: &CompatibleCall,
    response: UpstreamResponse,
) -> Result<OperationResult, OperationError> {
    let reply: ChatResponse = body::parse(response, "chat")?;
    let client = reply.for_client(call.chat.client_model.as_deref());
    Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
        client,
    ))))
}

fn content_error(error: &ChatContentError) -> OperationError {
    provider_error(
        error.status_code(),
        HeaderMap::new(),
        error.to_string().into_bytes(),
    )
}
