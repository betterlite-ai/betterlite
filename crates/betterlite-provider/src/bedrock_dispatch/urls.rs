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
use betterlite_bedrock::openai_invoke::{
    Surface,
    urls::{UrlRequest, complete_url},
};
use betterlite_bedrock::signing::target::RegionInputs;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;

// The endpoint each selected config builds: the Claude Platform and Mantle bases, the OpenAI invoke surfaces and
// the default invoke route.
pub(super) fn destination(
    call: &Completion,
    runtime: &BedrockRuntime,
    regions: RegionInputs<'_>,
    optional_params: &Params,
) -> Result<String, OperationError> {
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

fn special_url(
    call: &Completion,
    runtime: &BedrockRuntime,
    regions: RegionInputs<'_>,
    options: &Params,
) -> Result<String, OperationError> {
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
            .map_err(|error| match error {
                PlatformInputError::Signing(source) => signing(source),
                other => classified(other.status_code(), other),
            });
    }
    let globals = mantle_globals(runtime, regions);
    if call.target.is_some() {
        return mantle_chat::url::complete_url(api_base, &call.model, options, &globals)
            .map_err(rejected);
    }
    let params = ChatEndpointParams {
        model: Some(&call.model),
        api_base,
        api_key: call.api_key.as_ref(),
        aws_region_name: options
            .get("aws_region_name")
            .map(|raw| serde_json::from_str(raw.get()))
            .transpose()
            .map_err(rejected)?,
    };
    let base = chat_endpoint_inputs(params, &globals, &call.price_map)
        .map_err(rejected)?
        .api_base;
    Ok(format!("{}/chat/completions", base.trim_end_matches('/')))
}
