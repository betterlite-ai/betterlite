use super::{
    Body, ChatOperation, Deployment, Object, OperationError, chat_request_fields, convert, failed,
};
use betterlite_core::xai_mistral::Efforts;
use betterlite_openai::chat_content::{ChatContent, RefuseDownloads};
use betterlite_openai::mistral_chat::request;
use betterlite_openai::mistral_options;
use betterlite_openai::xai_chat::{params, request as grok};
use std::collections::BTreeMap;
pub(super) fn chat_body(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
) -> Result<Body, OperationError> {
    let fields = chat_request_fields(&chat.request)?.params;
    let messages = &chat.request.messages;
    if deployment.model.starts_with("xai/") {
        let supports = deployment
            .regional
            .as_deref()
            .is_some_and(|runtime| runtime.supports_reasoning(model, "xai"));
        let mut mapped = Body::new();
        params::map_openai_params(model, supports, &convert(fields)?, &mut mapped)
            .map_err(|error| failed(error.to_string()))?;
        return grok::transform_request(&ChatContent {
            model,
            messages,
            optional_params: &mapped,
            provider: Some("xai"),
            api_base: Some(&deployment.api_base),
            global_api_base: None,
            openai_system_messages_first: false,
            environment: &BTreeMap::new(),
            downloads: &RefuseDownloads,
        })
        .map_err(|error| failed(error.to_string()));
    }
    mistral_body(chat, deployment, model, convert(fields)?)
}

fn mistral_body(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
    input: Object,
) -> Result<Body, OperationError> {
    let messages = &chat.request.messages;
    let mut output = Object::new();
    let selector = Efforts(deployment.anthropic.as_deref().map(|runtime| &runtime.map));
    mistral_options::map_openai_params(
        &input.into_iter().collect::<Vec<_>>(),
        &mut output,
        model,
        &selector,
        mistral_options::STANDALONE_MAX_RECURSE_DEPTH,
    );
    request::transform_request(&request::RequestTransform {
        model,
        messages,
        optional_params: &convert(output)?,
        downloads: &RefuseDownloads,
    })
    .map_err(|error| failed(error.to_string()))
}
