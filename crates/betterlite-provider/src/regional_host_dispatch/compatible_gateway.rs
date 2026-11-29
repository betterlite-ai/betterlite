use std::collections::BTreeMap;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_openai::ai21_chat;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::chat_content::{ChatContent, ChatContentError, Mode, RefuseDownloads};
use betterlite_openai::dashscope_chat::{DashscopeChatConfig, TransformInput};
use betterlite_openai::dashscope_family::{self, DashscopeFamily, FamilyEnv};
use betterlite_openai::modelscope_chat;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers, Object as OpenAiObject, OpenAiConfig,
    OpenAiSettings,
};
use betterlite_openai::tencent_chat::{self, TencentParams};
use betterlite_openai::volcengine_chat;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::message_content::Message;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, Method};
use secrecy::ExposeSecret as _;
use url::Url;

use crate::operation::{ChatCompletion, ChatOperation, OperationError, OperationResult};
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::regional_host_dispatch::logging as regional_logging;
use crate::transform_retry::TransformRetry;

use super::gateway::prepare::dispatched;
use super::gateway::{
    Call, CompatibleCall, Regional, RegionalPrepared, RegionalRequest, dispatch_error, failure,
    provider_error, unavailable,
};

mod tests;

// _complete_custom_openai: get_llm_provider's base and key, then the provider's own OpenAI chat body.
pub(super) fn prepare(
    regional: Regional,
    operation: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    stream: bool,
) -> Result<PreparedRequest, OperationError> {
    let fields = body::chat_request_fields(&operation.request)?;
    let messages: Vec<Message> =
        regional_logging::convert(&operation.request.messages).map_err(dispatch_error)?;
    let mut chat_messages = operation.request.messages.clone();
    if matches!(regional, Regional::Modelscope) {
        modelscope_chat::flatten_messages(&mut chat_messages)
            .map_err(|error| failure(error.to_string()))?;
    }
    let (policy, _call_drop) = body::parameter_policy(&fields.params, deployment)?;
    let supported = supported_names(regional, &deployment.model, deployment, catalog)?;
    let mapping =
        body::listed_parameters(&fields.params, &supported, &deployment.model, deployment)?;
    let standard: OpenAiObject = body::convert(mapping.standard)?;
    let mut optional = mapped(regional, &standard, deployment, catalog)?;
    let extra: Object = body::convert(mapping.provider_fields)?;
    merge_extra(&mut optional, extra)?;
    body::drop_nested_paths(&mut optional, &policy.additional_drop_params)?;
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
    let url = complete_url(regional, deployment)?;
    let headers = authorization(deployment)?;
    let chat = chat_call(
        &url,
        headers,
        &body,
        deployment,
        operation.request.model.as_deref(),
    )?;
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

// The seven arms all run an OpenAI chat config whose supported names and mapper differ per provider.
fn supported_names(
    regional: Regional,
    model: &str,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
) -> Result<Vec<&'static str>, OperationError> {
    match regional {
        Regional::Dashscope | Regional::Qwencloud | Regional::QwenAiPlatform => {
            Ok(DashscopeChatConfig::supported_params(model, catalog))
        }
        Regional::Ai21Chat => Ok(ai21_chat::SUPPORTED_OPENAI_PARAMS.to_vec()),
        Regional::Modelscope => Ok(openai_config().supported_params(model, catalog)),
        Regional::Tencent => Ok(tencent_chat::supported_params(
            model,
            &openai_config(),
            catalog,
            reasons(deployment, model),
        )),
        Regional::Volcengine => Ok(volcengine_chat::params::SUPPORTED_OPENAI_PARAMS.to_vec()),
        Regional::Gigachat | Regional::Minimax | Regional::NlpCloud => Err(unavailable(regional)),
    }
}

fn mapped(
    regional: Regional,
    standard: &OpenAiObject,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
) -> Result<Object, OperationError> {
    let mut optional = OpenAiObject::new();
    match regional {
        Regional::Ai21Chat => ai21_chat::map_openai_params(standard, &mut optional),
        Regional::Volcengine => volcengine_chat::params::map_openai_params(standard, &mut optional)
            .map_err(|error| failure(error.to_string()))?,
        Regional::Tencent => TencentParams {
            config: &openai_config(),
            catalog,
            supports_reasoning: reasons(deployment, &deployment.model),
            // the adaptive rewrite reads a capability betterlite has no source for, so an enabled payload stays as sent
            supports_adaptive_thinking: false,
        }
        .map(&deployment.model, standard, &mut optional),
        Regional::Dashscope
        | Regional::Qwencloud
        | Regional::QwenAiPlatform
        | Regional::Modelscope => {
            optional = standard.clone();
        }
        Regional::Gigachat | Regional::Minimax | Regional::NlpCloud => {
            return Err(unavailable(regional));
        }
    }
    body::convert(optional)
}

fn openai_config() -> OpenAiConfig {
    OpenAiConfig {
        family: ConfigFamily::OpenAi,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    }
}

fn reasons(deployment: &Deployment, model: &str) -> bool {
    deployment
        .regional
        .as_deref()
        .is_some_and(|runtime| runtime.supports_reasoning(model, tencent_chat::PROVIDER))
}

// add_provider_specific_params_to_optional_params: the caller's own provider names go under extra_body, over the map's.
fn merge_extra(optional: &mut Object, provider: Object) -> Result<(), OperationError> {
    if provider.is_empty() {
        return Ok(());
    }
    let mut extra = match optional.shift_remove("extra_body") {
        None => Object::new(),
        Some(Json::Object(existing)) => existing,
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(failure(String::from(
                "the extra_body parameter is not an object",
            )));
        }
    };
    extra.extend(provider);
    optional.insert(String::from("extra_body"), Json::Object(extra));
    Ok(())
}

// The OpenAI client merges extra_body into the request last, so its keys land at the top level over the body's.
fn flatten_extra(body: &mut Object) -> Result<(), OperationError> {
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

fn transform(
    regional: Regional,
    model: &str,
    messages: &[ChatMessage],
    optional: &Object,
    deployment: &Deployment,
) -> Result<Object, OperationError> {
    let environment: BTreeMap<String, String> = BTreeMap::new();
    match regional {
        Regional::Dashscope | Regional::Qwencloud | Regional::QwenAiPlatform => {
            let brand = family(regional).ok_or_else(|| unavailable(regional))?;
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
                .map_err(content_error)
        }
        Regional::Ai21Chat | Regional::Modelscope | Regional::Tencent | Regional::Volcengine => {
            ChatContent {
                model,
                messages,
                optional_params: optional,
                provider: Some(regional.slug()),
                api_base: Some(deployment.api_base.as_str()).filter(|base| !base.is_empty()),
                global_api_base: None,
                openai_system_messages_first: false,
                environment: &environment,
                downloads: &RefuseDownloads,
            }
            .transform(Mode::Sync)
            .map_err(content_error)?
            .to_body()
            .map_err(content_error)
        }
        Regional::Gigachat | Regional::Minimax | Regional::NlpCloud => Err(unavailable(regional)),
    }
}

// The gateway resolves no base or key from the environment: the deployment already carries get_llm_provider's values.
fn empty_family_env() -> FamilyEnv {
    FamilyEnv {
        base: None,
        brand_key: None,
        fallback_key: None,
        rerank_base: None,
        image_base: None,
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
fn gpt_complete_url(api_base: Option<&str>) -> String {
    let base = api_base.unwrap_or_default().trim_end_matches('/');
    if base.contains("chat/completions") {
        return base.to_owned();
    }
    format!("{base}/chat/completions")
}

// The arm's key is the deployment's, else litellm.api_key; the OpenAI key and organization never reach these hosts.
fn authorization(deployment: &Deployment) -> Result<HeaderMap, OperationError> {
    let litellm_key = deployment
        .regional
        .as_deref()
        .and_then(|runtime| runtime.keys().api_key.as_ref());
    let key = deployment.api_key.as_ref().or(litellm_key);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(key) = key {
        headers.insert(
            AUTHORIZATION,
            body::authorization_value(&format!("Bearer {}", key.expose_secret()))?,
        );
    }
    Ok(headers)
}

fn chat_call(
    url: &str,
    headers: HeaderMap,
    body: &Object,
    deployment: &Deployment,
    request_model: Option<&str>,
) -> Result<PreparedChat, OperationError> {
    let parsed = Url::parse(url).map_err(|source| {
        failure(format!(
            "the compatible chat url {url} cannot be read: {source}"
        ))
    })?;
    let encoded = serde_json::to_vec(&Json::Object(body.clone()))
        .map_err(|source| OperationError::Encode { source })?;
    Ok(PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url: parsed,
            headers,
            body: encoded,
            deadline: deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: request_model.map(str::to_owned),
    })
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

// The provider's own SSE, relayed to the client as it arrived.
pub(super) fn stream(response: StreamResponse) -> OperationResult {
    OperationResult::Stream(Box::new(response))
}

fn content_error(error: ChatContentError) -> OperationError {
    provider_error(
        error.status_code(),
        HeaderMap::new(),
        error.to_string().into_bytes(),
    )
}
