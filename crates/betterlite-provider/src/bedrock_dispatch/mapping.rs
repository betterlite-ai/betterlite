use super::{
    Completion,
    gateway::{classified, rejected},
    transform::{Environment, Inputs},
};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::OperationError;
use crate::prepared::body::{
    chat_request_fields, convert, drop_nested_paths, listed_parameters, parameter_policy,
};
use betterlite_anthropic::anthropic_capability_catalog::{CatalogSources, DropParams};
use betterlite_anthropic::params::{self as anthropic, ParamsRequest};
use betterlite_bedrock::{
    claude_invoke::params as claude,
    converse_options::supported::supported_openai_params,
    converse_params::compose::{ConverseParamsRequest, map_openai_params},
    invoke_primitives::config::{self, Params},
    legacy_models::{family::Family, mapping as classic},
    mantle_settings::chat::MantleChatConfig,
    model_routes::{ParamMap, ParamValue},
    moonshot,
    openai_invoke::params::{self, Mapping},
    pegasus::options as pegasus,
    qwen_deepseek::options,
};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_models::{
    decisions::Json,
    params::{ParameterError, ParameterPolicy, classification::CHAT_STANDARD_PARAMETER_NAMES},
};
use betterlite_openai::compatible_wire::ChatParams;
use indexmap::IndexMap;

struct Requested {
    selected: ParamMap,
    existing: ParamMap,
    policy: ParameterPolicy,
    drop_flags: DropParams,
    extra_body: Option<ParamMap>,
}

fn split(input: &Inputs<'_>, names: &[&'static str]) -> Result<Requested, OperationError> {
    let call = input.call;
    let mut options = call.optional.clone();
    if call.tag != Tag::Converse {
        options.shift_remove("model_id");
    }
    let fields = chat_request_fields(&input.chat.request)?.params;
    let (policy, local) = parameter_policy(&fields, input.deployment)?;
    let drop_flags = DropParams {
        global: input.deployment.global_drop_params,
        call: local,
    };
    let listed = listed_parameters(&fields, names, &call.model, input.deployment)?;
    options.retain(|name, _| !listed.dropped_fields.contains(name));
    // The handler pops extra_body before the provider transform: Converse nests it, the HTTP body merges it on top.
    let extra_body = match options.shift_remove("extra_body") {
        None | Some(ParamValue::Null) => None,
        Some(ParamValue::Mapping(extra)) => Some(extra),
        Some(_) => {
            return Err(OperationError::Parameters {
                source: ParameterError::NotAnObject {
                    name: String::from("extra_body"),
                },
            });
        }
    };
    let (requested, existing): (ParamMap, ParamMap) = options
        .into_iter()
        .partition(|(name, _)| names.contains(&name.as_str()));
    Ok(Requested {
        selected: requested,
        existing,
        policy,
        drop_flags,
        extra_body,
    })
}

#[rustfmt::skip]
pub(super) async fn parameters<'env>( input: &'env Inputs<'_>, shared: &'env AnthropicRuntime, env: &mut Environment<'env>, catalogs: &'env CatalogSources<'env>, ) -> Result<Completion, OperationError> {
    // Direct Mantle maps max_completion_tokens to max_tokens and extends the GPT list with model capabilities.
    let direct_mantle = input.call.tag == Tag::Mantle && input.call.target.is_none();
    let config = MantleChatConfig::new(None).openai;
    #[rustfmt::skip]
    let parent=ChatParams{config:&config,catalog:&input.runtime.catalog,replace_max_completion_tokens:direct_mantle};
    let names = supported(input, &parent, env, catalogs).await;
    #[rustfmt::skip]
    let Requested { selected, mut existing, policy, drop_flags, extra_body } = split(input, &names)?;
    let model = &input.call.model;
    #[rustfmt::skip]
    let mapped = match input.call.mapping_tag {
        Tag::Converse|Tag::Nova=>{
            let request=ConverseParamsRequest{model,drop:drop_flags,non_default_params:&selected,catalogs,budgets:&shared.budgets,lookup:shared,packaged:&shared.catalog};
            map_openai_params(&request,&mut existing,env,&mut IndexMap::new()).await.map_err(|error|classified(error.status_code(),error))?;
            existing
        }
        Tag::RuntimeChatCompletions=>{
            let request=Mapping{parent,model,requested:&selected,existing:&existing,settings:&input.runtime.drops,drop_params:policy.drop_params};
            params::map_params(request,env).await.map_err(rejected)?
        }
        Tag::Mantle if direct_mantle=>map_compatible(parent.replace_max_completion_tokens,selected,existing),
        Tag::ClaudePlatform => {
            let request = ParamsRequest { model, provider: "bedrock", drop: drop_flags, budgets: &shared.budgets, default_max_tokens: shared.max_tokens, catalogs };
            let mut options = convert(existing)?;
            anthropic::map_openai_params(&request, &convert(selected)?, &mut options, env).await.map_err(|error| classified(error.status_code(), error))?;
            convert(options)?
        }
        Tag::AnthropicClaude | Tag::Mantle => {
            let request=claude::MapParamsRequest{model,drop:drop_flags,budgets:&shared.budgets,default_max_tokens:shared.max_tokens,catalogs,packaged:&shared.catalog,lookup:shared};
            let mut options=convert(existing)?;
            claude::map_openai_params(&request,&convert(selected)?,&mut options,env).await.map_err(|error|classified(error.status_code(),error))?;
            convert(options)?
        }
        Tag::Moonshot=>moonshot_options(input,shared,selected,existing)?,
        Tag::OpenAi=>map_compatible(parent.replace_max_completion_tokens,selected,existing),
        tag @ (Tag::Titan|Tag::Anthropic|Tag::Llama|Tag::Ai21|Tag::Cohere|Tag::Mistral|Tag::TwelveLabs|Tag::Qwen3|Tag::Qwen2|Tag::Invoke|Tag::InvokeAgent|Tag::DeepSeekR1|Tag::AgentCore)=>map_family(tag,model,selected,existing,drop_flags)?,
    };
    finish(input.call, mapped, extra_body, &policy)
}

#[rustfmt::skip]
fn finish( call: &Completion, mut mapped: ParamMap, extra_body: Option<ParamMap>, policy: &ParameterPolicy, ) -> Result<Completion, OperationError> {
    if let Some(extra) = extra_body {
        mapped.insert("extra_body".to_owned(), ParamValue::Mapping(extra));
    }
    drop_nested_paths(&mut mapped, &policy.additional_drop_params)?;
    if call.tag == Tag::RuntimeChatCompletions {
        mapped.insert("stream".to_owned(), ParamValue::Bool(call.stream.0));
    }
    let mut result = call.clone();
    if result.tag != Tag::Converse {
        result.json_mode = mapped
            .shift_remove("json_mode")
            .map(convert)
            .transpose()?
            .flatten();
        if let Some(ParamValue::Mapping(extra)) = mapped.shift_remove("extra_body") {
            result.extra_body = Some(extra);
        }
    }
    result.optional = mapped;
    Ok(result)
}

// The selected config's own supported list already accepted these names, so the generic OpenAI list must not filter again.
#[rustfmt::skip]
pub(super) fn map_compatible(replace_max_completion_tokens: bool, requested: ParamMap, mut existing: ParamMap) -> ParamMap {
    let completion_limit = requested.get("max_completion_tokens").cloned();
    existing.extend(requested);
    if replace_max_completion_tokens && let Some(limit) = completion_limit {
        existing.insert("max_tokens".to_owned(), limit);
        existing.shift_remove("max_completion_tokens");
    }
    existing
}

#[rustfmt::skip]
async fn supported(input: &Inputs<'_>, parent: &ChatParams<'_>, env: &mut Environment<'_>, catalogs: &CatalogSources<'_>) -> Vec<&'static str> {
    let model = &input.call.model;
    #[rustfmt::skip]
    let dynamic = match input.call.mapping_tag {
        Tag::Converse|Tag::Nova=>supported_openai_params(model,env,catalogs).await,
        Tag::Mantle if input.call.target.is_none()=>MantleChatConfig::new(None).supported_params(model,parent.catalog,env).await,
        Tag::AnthropicClaude|Tag::ClaudePlatform|Tag::Mantle=>return claude::get_supported_openai_params(model,env,catalogs).await,
        Tag::Moonshot=>return moonshot::Config::default().supported_params(model,parent.catalog),
        Tag::OpenAi=>return parent.config.supported_params(model,parent.catalog),
        Tag::RuntimeChatCompletions=>return params::supported_params(parent.config,parent.catalog,model,env).await,
        tag @ (Tag::Titan|Tag::Anthropic|Tag::Llama|Tag::Ai21|Tag::Cohere|Tag::Mistral|Tag::TwelveLabs|Tag::Qwen3|Tag::Qwen2|Tag::Invoke|Tag::InvokeAgent|Tag::DeepSeekR1|Tag::AgentCore)=>return family_names(tag).to_vec(),
    };
    CHAT_STANDARD_PARAMETER_NAMES
        .iter()
        .copied()
        .chain(["requestMetadata", "output_config"])
        .filter(|name| dynamic.iter().any(|key| key.as_str() == *name))
        .collect()
}

const fn family(tag: Tag) -> Option<Family> {
    match tag {
        Tag::Titan => Some(Family::Titan),
        Tag::Llama => Some(Family::Llama),
        Tag::Anthropic => Some(Family::Anthropic),
        Tag::Cohere => Some(Family::Cohere),
        Tag::Ai21 => Some(Family::Ai21),
        Tag::Mistral => Some(Family::Mistral),
        Tag::Converse
        | Tag::ClaudePlatform
        | Tag::Mantle
        | Tag::OpenAi
        | Tag::RuntimeChatCompletions
        | Tag::AnthropicClaude
        | Tag::AgentCore
        | Tag::InvokeAgent
        | Tag::Moonshot
        | Tag::DeepSeekR1
        | Tag::TwelveLabs
        | Tag::Qwen3
        | Tag::Qwen2
        | Tag::Nova
        | Tag::Invoke => None,
    }
}
pub(super) fn family_names(tag: Tag) -> &'static [&'static str] {
    if let Some(classic) = family(tag) {
        return classic::supported_openai_params(classic);
    }
    if matches!(tag, Tag::Qwen2 | Tag::Qwen3) {
        return &options::SUPPORTED_OPENAI_PARAMS;
    }
    if tag == Tag::TwelveLabs {
        return &pegasus::SUPPORTED_OPENAI_PARAMS;
    }
    if tag == Tag::Invoke {
        return &config::SUPPORTED_OPENAI_PARAMS;
    }
    if tag == Tag::AgentCore {
        return &[];
    }
    CHAT_STANDARD_PARAMETER_NAMES
}

#[rustfmt::skip]
pub(super) fn map_family( tag: Tag, model: &str, requested: ParamMap, mut existing: ParamMap, drop: DropParams, ) -> Result<ParamMap, OperationError> {
    if let Some(family) = family(tag) {
        let request = classic::MappingRequest {
            family,
            model,
            non_default: &convert(requested)?,
            optional: convert(existing)?,
            drop_params: drop.call,
            global_drop_params: drop.global,
        };
        return convert(classic::map_openai_params(request));
    }
    if tag == Tag::TwelveLabs {
        return convert(
            pegasus::map_openai_params(&convert(requested)?, convert(existing)?)
                .map_err(rejected)?,
        );
    }
    if tag == Tag::Invoke {
        return convert(config::map_openai_params(
            &convert(requested)?,
            convert(existing)?,
        ));
    }
    existing.extend(requested);
    Ok(existing)
}

pub(super) fn qwen(input: &Inputs<'_>) -> Result<IndexMap<String, Json>, OperationError> {
    let messages: Vec<_> = convert(&input.chat.request.messages)?;
    let params = options::map_openai_params(&convert(&input.call.optional)?, Params::new());
    convert(options::transform_request(&messages, &params).map_err(rejected)?)
}

fn moonshot_options(
    input: &Inputs<'_>,
    shared: &AnthropicRuntime,
    selected: ParamMap,
    existing: ParamMap,
) -> Result<ParamMap, OperationError> {
    let catalog = moonshot::Catalog {
        openai: &input.runtime.catalog,
        models: &shared.catalog,
    };
    let mut options = convert(existing)?;
    moonshot::Config::default().map_params(
        &input.call.model,
        &convert(selected)?,
        &mut options,
        &catalog,
    );
    convert(options)
}
