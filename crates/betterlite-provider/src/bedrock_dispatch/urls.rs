use super::gateway::{classified, rejected};
use super::runtime::{CallValues, mantle_globals};
use super::transform::Inputs;
use super::wire::signing;
use super::{Call, Globals};
use crate::operation::OperationError;
use betterlite_bedrock::claude_platform_inputs::endpoint::{self, UrlInputs};
use betterlite_bedrock::claude_platform_inputs::error::PlatformInputError;
use betterlite_bedrock::invoke_agent::url::{self as agent, InvokeEnvironment as AgentEnvironment};
use betterlite_bedrock::invoke_primitives::config::Params;
use betterlite_bedrock::invoke_primitives::url::{
    CompleteUrl, InvokeEnvironment, invoke_model_url,
};
use betterlite_bedrock::mantle_chat;
use betterlite_bedrock::mantle_inputs::chat_endpoint::{ChatEndpointParams, chat_endpoint_inputs};
use betterlite_bedrock::mantle_inputs::error::MantleInputError;
use betterlite_bedrock::mantle_inputs::records::MantleGlobals;
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_bedrock::openai_invoke::{
    Surface,
    urls::{UrlRequest, complete_url},
};
use betterlite_bedrock::signing::target::RegionInputs;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;

#[rustfmt::skip]
pub(super) fn destination( inputs: &Inputs<'_>, values: CallValues<'_>, regions: RegionInputs<'_>, optional_params: &Params, ) -> Result<String, OperationError> {
    let call = inputs.call;
    let api_base = call.api_base.as_deref();
    let model = &call.model;
    let stream = call.stream.0;
    let environment = InvokeEnvironment {
        region_name: regions.environment_region_name,
        region: regions.environment_region,
        session_region: regions.session_region,
        runtime_endpoint: values.runtime_endpoint,
    };
    if matches!(call.tag, Tag::ClaudePlatform | Tag::Mantle) {
        return special_url(inputs, values, regions, optional_params);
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
fn special_url( inputs: &Inputs<'_>, values: CallValues<'_>, regions: RegionInputs<'_>, options: &Params, ) -> Result<String, OperationError> {
    let call = inputs.call;
    let runtime = inputs.runtime;
    let api_base = call.api_base.as_deref();
    if call.tag == Tag::ClaudePlatform {
        let request = UrlInputs {
            api_base,
            litellm_api_base: runtime.globals.api_base.as_deref(),
            optional_params: &call.optional,
        };
        let mut endpoints = runtime.endpoints.clone();
        endpoints.aws_region_name = regions.environment_region_name.map(str::to_owned);
        endpoints.aws_region = values.region.map(str::to_owned);
        endpoints.aws_bedrock_runtime_endpoint = values.runtime_endpoint.map(str::to_owned);
        return endpoint::complete_url(&request, inputs.platform, &endpoints)
            .map_err(|error| {
                if let PlatformInputError::Signing(source) = error {
                    return signing(source);
                }
                classified(error.status_code(), error)
            });
    }
    // the credential stage's per-call answers when it ran, else the names the sections read at load
    let staged = inputs.deployment.aws_environment.as_ref();
    let globals = staged.map_or_else(|| mantle_globals(&runtime.globals.mantle, regions), MantleGlobals::from);
    mantle_chat::url::complete_url(api_base, &call.model, options, &globals).map_err(rejected)
}

// The provider resolves the regional base before handing the region-free model to HTTP completion.
pub(super) fn mantle_endpoint(input: &mut Call, globals: &Globals) -> Result<(), MantleInputError> {
    let plan = &mut input.plan;
    let regions = RegionInputs {
        environment_region_name: plan.settings.aws_region_name.as_deref(),
        environment_region: plan.settings.aws_region.as_deref(),
        session_region: plan.settings.session_region.as_deref(),
    };
    let params = ChatEndpointParams {
        model: Some(&plan.model),
        api_base: plan.api_base.as_deref(),
        api_key: input.api_key.as_ref(),
        aws_region_name: plan.aws_region_name.as_deref(),
    };
    let staged = input.aws_environment.as_ref();
    let mantle = staged.map_or_else(
        || mantle_globals(&globals.mantle, regions),
        MantleGlobals::from,
    );
    let endpoint = chat_endpoint_inputs(params, &mantle, &plan.price_map)?;
    plan.api_base = Some(endpoint.api_base);
    input.api_key = endpoint.api_key;
    let (_, model) = split_region_prefix(&plan.model);
    plan.model = model.to_owned();
    Ok(())
}

pub(super) fn agent_endpoint(
    inputs: &Inputs<'_>,
    region_inputs: RegionInputs<'_>,
    runtime_endpoint: Option<&str>,
) -> Result<String, OperationError> {
    let call = inputs.call;
    let runtime = inputs.runtime;
    agent::complete_url(agent::CompleteUrl {
        api_base: call.api_base.as_deref(),
        model: &call.model,
        optional_params: &call.optional,
        environment: AgentEnvironment {
            runtime_endpoint,
            region_inputs,
        },
        generated_session_id: (runtime.sources.clock.next_id)(),
    })
    .map_err(rejected)
}
