use super::{Completion, gateway::rejected, mapping::map_compatible, wire};
use crate::operation::{ChatOperation, OperationError};
use crate::prepared::{
    PreparedRequest,
    body::{chat_request_fields, convert, drop_nested_paths, listed_parameters, parameter_policy},
    deployment::Deployment,
};
use crate::regional_host_dispatch::compatible_gateway::{flatten_extra, openai_body};
use betterlite_bedrock::{
    mantle_settings::chat::MantleChatConfig,
    model_routes::{ParamMap, ParamValue},
    nova_chat::direct,
    signing::request::AwsSignedRequest,
};
use betterlite_openai::{
    compatible_wire::{ChatParams, EndpointType, validate_environment},
    openai_base_config::CatalogCapabilities,
};
use betterlite_prompts::arguments::json::{Json, Object};

pub(super) fn prepare(
    chat: &ChatOperation,
    deployment: &Deployment,
    call: &Completion,
    catalog: &CatalogCapabilities,
) -> Result<PreparedRequest, OperationError> {
    let mut options = call.optional.clone();
    let custom = options.shift_remove("custom_endpoint") == Some(ParamValue::Bool(true));
    let (url, headers) = validate_environment(
        call.api_key.as_ref(),
        call.api_base.as_deref(),
        EndpointType::ChatCompletions,
        None,
        custom,
    )
    .map_err(rejected)?;
    let mut body = nova_body(chat, deployment, &url, catalog, options)?;
    body.insert("stream".to_owned(), Json::Bool(call.stream.0));
    flatten_extra(&mut body)?;
    let request = AwsSignedRequest {
        method: "POST".to_owned(),
        url,
        headers: headers.into_iter().collect(),
        body: serde_json::to_vec(&body).map_err(rejected)?,
    };
    let mut prepared = Box::new(wire::http(request, deployment.timeout)?);
    prepared.client_model.clone_from(&chat.request.model);
    Ok(if call.stream.0 {
        PreparedRequest::Stream(prepared)
    } else {
        PreparedRequest::Chat(prepared)
    })
}

fn nova_body(
    chat: &ChatOperation,
    deployment: &Deployment,
    url: &str,
    catalog: &CatalogCapabilities,
    mut options: ParamMap,
) -> Result<Object, OperationError> {
    let fields = chat_request_fields(&chat.request)?.params;
    let (policy, _) = parameter_policy(&fields, deployment)?;
    let names = &direct::SUPPORTED_OPENAI_PARAMS;
    let model = &deployment.model;
    let listed = listed_parameters(&fields, names, model, deployment)?;
    options.retain(|name, _| {
        !listed.dropped_fields.contains(name)
            && !matches!(
                name.as_str(),
                "base_model" | "max_retries" | "model_id" | "fake_stream" | "json_mode"
            )
    });
    if let Some(ParamValue::Mapping(extra)) = options.get_mut("extra_body") {
        extra.retain(|name, _| !listed.dropped_fields.contains(name));
    }
    let (requested, existing) = options
        .into_iter()
        .partition(|(name, _)| names.contains(&name.as_str()));
    let config = MantleChatConfig::new(None).openai;
    let parent = ChatParams {
        config: &config,
        catalog,
        replace_max_completion_tokens: true,
    };
    let mut mapped = map_compatible(&parent, model, requested, existing)?;
    drop_nested_paths(&mut mapped, &policy.additional_drop_params)?;
    openai_body(
        model,
        &chat.request.messages,
        &convert(mapped)?,
        "amazon_nova",
        url,
    )
}
