use super::{Completion, gateway::rejected, wire};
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
use betterlite_prompts::arguments::json::Json;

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
    options.shift_remove("model_id");
    options.shift_remove("fake_stream");
    let fields = chat_request_fields(&chat.request)?.params;
    let (policy, _) = parameter_policy(&fields, deployment)?;
    let listed = listed_parameters(
        &fields,
        &direct::SUPPORTED_OPENAI_PARAMS,
        &call.model,
        deployment,
    )?;
    options.retain(|name, _| !listed.dropped_fields.contains(name));
    options.retain(|key, _| !matches!(key.as_str(), "base_model" | "max_retries"));
    let (requested, existing): (ParamMap, ParamMap) = options
        .into_iter()
        .partition(|(name, _)| direct::SUPPORTED_OPENAI_PARAMS.contains(&name.as_str()));
    // AmazonNovaChatConfig is OpenAI-like: its mapper replaces max_completion_tokens with max_tokens.
    let config = MantleChatConfig::new(None).openai;
    #[rustfmt::skip]
    let parent=ChatParams{config:&config,catalog,replace_max_completion_tokens:true};
    let mut mapped = convert(existing)?;
    parent.map(&call.model, &convert(requested)?, &mut mapped);
    mapped.remove("json_mode");
    // The OpenAI-like handler carries custom_prompt_dict separately and never adds it to data.
    let mut body = openai_body(
        &call.model,
        &chat.request.messages,
        &convert(mapped)?,
        "amazon_nova",
        &url,
    )?;
    body.insert("stream".to_owned(), Json::Bool(call.stream.0));
    flatten_extra(&mut body)?;
    drop_nested_paths(&mut body, &policy.additional_drop_params)?;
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
