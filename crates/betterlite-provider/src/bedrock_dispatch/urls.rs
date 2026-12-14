use super::Completion;
use super::gateway::{classified, rejected};
use super::runtime::{BedrockRuntime, mantle_globals};
use super::wire::signing;
use crate::operation::OperationError;
use betterlite_bedrock::claude_platform_inputs::endpoint::{self, UrlInputs};
use betterlite_bedrock::claude_platform_inputs::error::PlatformInputError;
use betterlite_bedrock::invoke_primitives::config::Params;
use betterlite_bedrock::invoke_primitives::url::{
    CompleteUrl, InvokeEnvironment, invoke_model_url,
};
use betterlite_bedrock::mantle_chat;
use betterlite_bedrock::mantle_inputs::chat_endpoint::{ChatEndpointParams, chat_endpoint_inputs};
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_bedrock::openai_invoke::{
    Surface,
    urls::{UrlRequest, complete_url},
};
use betterlite_bedrock::signing::target::RegionInputs;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_models::provider_defaults_a::policies::MantleEndpoint;

#[rustfmt::skip]
pub(super) fn destination( call: &Completion, runtime: &BedrockRuntime, regions: RegionInputs<'_>, optional_params: &Params, ) -> Result<String, OperationError> {
    let api_base = call.api_base.as_deref();
    let model = &call.model;
    let stream = call.stream.0;
    let environment = InvokeEnvironment {
        region_name: regions.environment_region_name,
        region: regions.environment_region,
        session_region: regions.session_region,
        runtime_endpoint: runtime.endpoints.aws_bedrock_runtime_endpoint.as_deref(),
    };
    if matches!(call.tag, Tag::ClaudePlatform | Tag::Mantle) {
        return special_url(call, runtime, regions, optional_params);
    }
    if matches!(call.tag, Tag::OpenAi | Tag::RuntimeChatCompletions) {
        let surface = if call.tag == Tag::OpenAi {
            Surface::Invoke
        } else {
            Surface::Runtime
        };
        #[rustfmt::skip]
        let url = UrlRequest { model, surface, api_base, optional_params, stream, environment };
        return complete_url(&url).map_err(rejected);
    }
    #[rustfmt::skip]
    let url = CompleteUrl { api_base, model, optional_params, stream, environment };
    let target = invoke_model_url(url).map_err(rejected)?;
    Ok(target.endpoint_url)
}

#[rustfmt::skip]
fn special_url( call: &Completion, runtime: &BedrockRuntime, regions: RegionInputs<'_>, options: &Params, ) -> Result<String, OperationError> {
    let api_base = call.api_base.as_deref();
    if call.tag == Tag::ClaudePlatform {
        let request = UrlInputs {
            api_base,
            litellm_api_base: runtime.globals.api_base.as_deref(),
            optional_params: &call.optional,
        };
        let mut endpoints = runtime.endpoints.clone();
        endpoints.aws_region_name = regions.environment_region_name.map(str::to_owned);
        return endpoint::complete_url(&request, &runtime.platform.environment, &endpoints)
            .map_err(|error| {
                if let PlatformInputError::Signing(source) = error {
                    return signing(source);
                }
                classified(error.status_code(), error)
            });
    }
    let globals = mantle_globals(runtime, regions);
    mantle_chat::url::complete_url(api_base, &call.model, options, &globals).map_err(rejected)
}

// Model capability lookup needs the same endpoint and region-free name as provider resolution.
pub(super) fn mantle_endpoint(
    call: &Completion,
    runtime: &BedrockRuntime,
    regions: RegionInputs<'_>,
    aws_region_name: Option<&str>,
) -> Result<MantleEndpoint, OperationError> {
    let globals = mantle_globals(runtime, regions);
    let params = ChatEndpointParams {
        model: Some(&call.model),
        api_base: call.api_base.as_deref(),
        api_key: call.api_key.as_ref(),
        aws_region_name,
    };
    let endpoint = chat_endpoint_inputs(params, &globals, &call.price_map).map_err(rejected)?;
    let (_, base_model) = split_region_prefix(&call.model);
    Ok(MantleEndpoint {
        api_base: endpoint.api_base,
        api_key: endpoint.api_key,
        base_model: base_model.to_owned(),
    })
}
