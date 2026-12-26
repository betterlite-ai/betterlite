use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_core::api::fal::images::settings::FalImageSettings;
use betterlite_core::api::fal::vision_chat::error::FalAIError;
use betterlite_core::api::fal::vision_chat::headers::{complete_url, validate_environment};
use betterlite_core::api::fal::vision_chat::optional_params::{
    Params, SUPPORTED_OPENAI_PARAMS, map_openai_params,
};
use betterlite_core::api::fal::vision_chat::reply::transform_response;
use betterlite_core::api::fal::vision_chat::request::transform_request;
use betterlite_openai::api::image_contracts::records::ImageHeaders;
use betterlite_openai::request::HeaderEntries;
use http::{HeaderMap, Method};
use secrecy::ExposeSecret as _;
use url::Url;

use crate::compatible_providers::credentials::{Link, first_set};
use crate::oci_chat::response::empty_response;
use crate::ollama_chat::ids::RandomIds;
use crate::operation::{
    ChatCompletion, ChatOperation, OperationError, OperationRequest, OperationResult, RequestKind,
    success,
};
use crate::prepared::body::{
    self,
    headers::{insert_sources, merged_sources, supplied_error},
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest, Upstream};
use crate::provider::credentials::{Passed, Resolved};
use crate::provider::subscription::{failure, provider_error};
use crate::transform_retry::TransformRetry;

const FAL_AI_API_KEY: Link<'static> = Link::Variable("FAL_AI_API_KEY");
const FAL_AI_API_BASE: Link<'static> = Link::Variable("FAL_AI_API_BASE");
// FalAIError carries LiteLLM's status, and the plain ValueError a missing key raises maps to a 500
const VALUE_ERROR_STATUS: u16 = 500;

// _complete_fal_ai: the call's key or litellm.api_key before FAL_AI_API_KEY, the call's base before FAL_AI_API_BASE
pub(super) async fn credentials(deployment: &mut Deployment) -> Result<(), OperationError> {
    let Some(runtime) = deployment.regional.clone() else {
        return Ok(());
    };
    let passed = Passed::from(&*deployment);
    let key_chain = [
        Link::Key(passed.api_key),
        Link::Key(runtime.compatible.api_key.as_ref()),
        FAL_AI_API_KEY,
    ];
    let api_key = first_set(&key_chain, &runtime.secrets).await?;
    let base_chain = [Link::Text(passed.api_base), FAL_AI_API_BASE];
    let api_base = first_set(&base_chain, &runtime.secrets).await?;
    Resolved {
        api_key,
        api_base: api_base.map(|base| base.expose_secret().to_owned()),
    }
    .apply(deployment);
    Ok(())
}

// get_optional_params runs first, then the stream refusal, then the handler's headers, URL and body in its own order
pub(super) fn prepare(
    request: &OperationRequest,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let (chat, stream) = match request.kind() {
        RequestKind::Chat(chat) => (chat, false),
        RequestKind::Stream(chat) => (chat, true),
        RequestKind::Embedding(_) | RequestKind::Other => {
            return Err(OperationError::UnsupportedOperation {
                provider: String::from("fal_ai"),
                operation: String::from("provider endpoint"),
            });
        }
    };
    let options = fal_options(chat, deployment)?;
    if stream {
        return Err(provider_error(400, &FalAIError::StreamingUnsupported));
    }
    let headers = fal_headers(chat, deployment)?;
    let url = endpoint(deployment)?;
    let fal_body = transform_request(&chat.request.messages, &options)
        .map_err(|error| provider_error(error.status().unwrap_or(VALUE_ERROR_STATUS), &error))?;
    let http = PreparedHttp {
        method: Method::POST,
        url,
        headers,
        body: serde_json::to_vec(&fal_body).map_err(|source| OperationError::Encode { source })?,
        deadline: deployment.timeout,
        body_limit: None,
    };
    Ok(PreparedRequest::Chat(Box::new(PreparedChat {
        http,
        retry: TransformRetry::DISABLED,
        client_model: Some(deployment.model.clone()),
    })))
}

// get_api_base: the resolved base, else fal.run, without its trailing slash, then the model minus one fal_ai/ prefix
fn endpoint(deployment: &Deployment) -> Result<Url, OperationError> {
    let api_base = Some(deployment.api_base.as_str()).filter(|base| !base.is_empty());
    let text = complete_url(&FalImageSettings::default(), api_base, &deployment.model);
    Url::parse(&text)
        .map_err(|error| failure(format!("the fal_ai URL {text} is not valid: {error}")))
}

// the supported names go through FalAIChatConfig.map_openai_params with the call's own drop flag; a provider field joins at the top level
fn fal_options(chat: &ChatOperation, deployment: &Deployment) -> Result<Params, OperationError> {
    let fields = body::chat_request_fields(&chat.request)?;
    let (_policy, call_drop) = body::parameter_policy(&fields.params, deployment)?;
    let model = deployment.model.as_str();
    let mapping =
        body::listed_parameters(&fields.params, &SUPPORTED_OPENAI_PARAMS, model, deployment)?;
    let standard: Params = body::convert(mapping.standard)?;
    let mut options = map_openai_params(&standard, Params::new(), model, call_drop)
        .map_err(|error| provider_error(error.status().unwrap_or(VALUE_ERROR_STATUS), &error))?;
    let extra: Params = body::convert(mapping.provider_fields)?;
    options.extend(extra);
    Ok(options)
}

// main.py passes `headers or litellm.headers`, and validate_environment puts the Fal key in last
fn fal_headers(chat: &ChatOperation, deployment: &Deployment) -> Result<HeaderMap, OperationError> {
    let supplied = chat
        .request
        .supplied_header_entries()
        .map_err(supplied_error)?;
    let caller: ImageHeaders = if supplied.is_empty() {
        deployment
            .regional
            .as_deref()
            .map(|runtime| runtime.embedding_rerank.provider.headers.clone())
            .unwrap_or_default()
    } else {
        supplied.into_iter().collect()
    };
    let settings = FalImageSettings::default();
    let validated = validate_environment(&settings, &caller, deployment.api_key.as_ref())
        .map_err(|error| provider_error(error.status().unwrap_or(VALUE_ERROR_STATUS), &error))?;
    let mut wire = HeaderMap::new();
    insert_sources(&mut wire, merged_sources(validated, &HeaderEntries::new()))?;
    Ok(wire)
}

// a refused reply keeps the provider's status and body; a 200 is rewritten into the first choice with its reasoning
pub(super) fn decode(
    prepared: &PreparedRequest,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    let mismatch = || OperationError::UnsupportedOperation {
        provider: String::from("fal_ai"),
        operation: String::from("stream"),
    };
    let (PreparedRequest::Chat(chat), Upstream::Buffered(response)) = (prepared, upstream) else {
        return Err(mismatch());
    };
    let Some(model) = chat.client_model.as_deref() else {
        return Err(mismatch());
    };
    let checked = success(response)?;
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    // the client sees a reply error as its status and text, which carry no provider headers
    let headers = ImageHeaders::new();
    let blank = empty_response(&RandomIds);
    let completion = transform_response(model, &headers, &checked.body, blank, created)
        .map_err(|error| provider_error(error.status().unwrap_or(VALUE_ERROR_STATUS), &error))?;
    let mut answer = completion.response;
    if let Some(choice) = answer.choices.first_mut() {
        choice.message.reasoning_content = completion.reasoning_content;
    }
    Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
        answer,
    ))))
}
