use super::{
    Completion,
    gateway::{classified, rejected},
    runtime::BedrockRuntime,
    transform::{Environment, Inputs},
};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::OperationError;
use crate::prepared::body::{
    chat_request_fields, convert, drop_nested_paths, listed_parameters, parameter_policy,
};
use betterlite_anthropic::anthropic_capability_catalog::{CatalogSources, DropParams};
use betterlite_bedrock::{
    claude_invoke::params as claude,
    converse_options::supported::supported_openai_params,
    converse_params::compose::{ConverseParamsRequest, map_openai_params},
    converse_response::environment as converse,
    invoke_primitives::{
        config::{self, Params},
        environment::validate_environment,
    },
    legacy_models::{family::Family, mapping as classic},
    mantle_chat::environment::chat_headers,
    mantle_settings::chat::MantleChatConfig,
    model_routes::{ParamMap, ParamValue},
    openai_invoke::{
        Surface,
        auth::{self, HeaderInput},
        params::{self, Mapping},
    },
    pegasus::options as pegasus,
    qwen_deepseek::options,
    request_policy::{Params as Metadata, RequestValue},
};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_models::{
    decisions::Json,
    params::{ParameterPolicy, classification::CHAT_STANDARD_PARAMETER_NAMES},
};
use betterlite_openai::{compatible_wire::ChatParams, openai_base_config::ConfigFamily};
use indexmap::IndexMap;
use serde_json::value::to_raw_value;

fn metadata(values: &ParamMap) -> Metadata {
    values
        .iter()
        .filter_map(|(name, value)| {
            let field = match value {
                ParamValue::Text(text) => RequestValue::Text(text.clone()),
                ParamValue::Mapping(fields) => RequestValue::Mapping(metadata(fields)),
                ParamValue::Bool(_)
                | ParamValue::Number(_)
                | ParamValue::Null
                | ParamValue::List(_) => return None,
            };
            Some((name.clone(), field))
        })
        .collect()
}

fn guardrail(call: &mut Completion) -> Result<Params, OperationError> {
    let mut raw = Params::new();
    if !matches!(
        call.tag,
        Tag::Converse
            | Tag::ClaudePlatform
            | Tag::AgentCore
            | Tag::OpenAi
            | Tag::RuntimeChatCompletions
    ) && let Some(config) = call.optional.shift_remove("guardrailConfig")
    {
        raw.insert(
            "guardrailConfig".to_owned(),
            to_raw_value(&config).map_err(rejected)?,
        );
    }
    Ok(raw)
}

pub(super) fn validate(
    call: &mut Completion,
    runtime: &BedrockRuntime,
    index: usize,
) -> Result<(), OperationError> {
    let policy = runtime.policy.as_ref();
    let fields = metadata(&call.metadata);
    let headers = convert(&call.headers)?;
    if call.tag == Tag::Mantle && call.target.is_none() {
        let project: Option<String> = call
            .metadata
            .get("aws_bedrock_project_id")
            .map(convert)
            .transpose()?;
        call.headers = MantleChatConfig::new(None).validate_environment(
            call.api_key.as_ref(),
            &call.headers,
            project.as_deref(),
        );
        return Ok(());
    }
    let mut raw = guardrail(call)?;
    #[rustfmt::skip]
    let merged=match call.tag{
        Tag::OpenAi|Tag::RuntimeChatCompletions=>{
            let surface=if call.tag==Tag::OpenAi{Surface::Invoke}else{Surface::Runtime};
            let input=HeaderInput{headers:&headers,api_key:call.api_key.as_ref(),configured_bearer:runtime.settings.deployments.get(index).and_then(|aws|aws.bearer_token.as_ref()),policy,litellm_params:&fields};
            auth::validate_environment(surface,&input).map_err(rejected)?
        }
        Tag::Converse=>converse::validate_environment(&headers,None,policy,&fields).map_err(rejected)?,
        Tag::ClaudePlatform|Tag::AgentCore=>return Ok(()),
        Tag::Mantle=>chat_headers(&headers,&mut raw,&fields,policy).map_err(rejected)?,
        Tag::Titan|Tag::Anthropic|Tag::AnthropicClaude|Tag::Llama|Tag::Ai21|Tag::Cohere|Tag::Mistral|Tag::TwelveLabs|Tag::Qwen3|Tag::Qwen2|Tag::Nova|Tag::Invoke|Tag::InvokeAgent|Tag::DeepSeekR1|Tag::Moonshot=>
            validate_environment(&headers,&mut raw,&fields,policy).map_err(rejected)?,
    };
    call.headers = merged.into_iter().collect();
    Ok(())
}

struct Requested {
    selected: ParamMap,
    existing: ParamMap,
    policy: ParameterPolicy,
    drop_flags: DropParams,
}

fn split(input: &Inputs<'_>, names: &[&'static str]) -> Result<Requested, OperationError> {
    let call = input.call;
    let mut options = call.optional.clone();
    if call.tag != Tag::Converse {
        options.shift_remove("model_id");
        options.shift_remove("fake_stream");
    }
    let fields = chat_request_fields(&input.chat.request)?.params;
    let (policy, local) = parameter_policy(&fields, input.deployment)?;
    #[rustfmt::skip]
    let drop_flags=DropParams{global:input.deployment.global_drop_params,call:local};
    let listed = listed_parameters(&fields, names, &call.model, input.deployment)?;
    options.retain(|name, _| !listed.dropped_fields.contains(name));
    let (requested, existing): (ParamMap, ParamMap) = options
        .into_iter()
        .partition(|(name, _)| names.contains(&name.as_str()));
    Ok(Requested {
        selected: requested,
        existing,
        policy,
        drop_flags,
    })
}

pub(super) async fn parameters<'env>(
    input: &'env Inputs<'_>,
    shared: &'env AnthropicRuntime,
    env: &mut Environment<'env>,
    catalogs: &'env CatalogSources<'env>,
) -> Result<Completion, OperationError> {
    let mut config = MantleChatConfig::new(None).openai;
    if input.call.tag == Tag::OpenAi {
        config.family = ConfigFamily::OpenAi;
    }
    #[rustfmt::skip]
    let parent=ChatParams{config:&config,catalog:&input.runtime.catalog,replace_max_completion_tokens:false};
    let names = supported(input, &parent, env, catalogs).await;
    #[rustfmt::skip]
    let Requested{selected, mut existing,policy,drop_flags}=split(input,&names)?;
    let model = &input.call.model;
    #[rustfmt::skip]
    let mut mapped=match input.call.tag{
        Tag::Converse|Tag::Nova=>{
            let request=ConverseParamsRequest{model,drop:drop_flags,non_default_params:&selected,catalogs,budgets:&shared.budgets,lookup:shared,packaged:&shared.catalog};
            map_openai_params(&request,&mut existing,env,&mut IndexMap::new()).await.map_err(|error|classified(error.status_code(),error))?;
            existing
        }
        Tag::OpenAi=>{
            let mut options=convert(existing)?;
            parent.map(model,&convert(selected)?,&mut options);
            convert(options)?
        }
        Tag::RuntimeChatCompletions=>{
            let request=Mapping{parent,model,requested:&selected,existing:&existing,settings:&input.runtime.drops,drop_params:policy.drop_params};
            params::map_params(request,env).await.map_err(rejected)?
        }
        Tag::AnthropicClaude=>{
            let request=claude::MapParamsRequest{model,drop:drop_flags,budgets:&shared.budgets,default_max_tokens:shared.max_tokens,catalogs,packaged:&shared.catalog,lookup:shared};
            let mut options=convert(existing)?;
            claude::map_openai_params(&request,&convert(selected)?,&mut options,env).await.map_err(|error|classified(error.status_code(),error))?;
            convert(options)?
        }
        tag @ (Tag::Titan|Tag::Anthropic|Tag::Llama|Tag::Ai21|Tag::Cohere|Tag::Mistral|Tag::TwelveLabs|Tag::Qwen3|Tag::Qwen2|Tag::Invoke|Tag::InvokeAgent|Tag::DeepSeekR1|Tag::Moonshot|Tag::AgentCore|Tag::ClaudePlatform|Tag::Mantle)=>map_family(tag,model,selected,existing,drop_flags)?,
    };
    drop_nested_paths(&mut mapped, &policy.additional_drop_params)?;
    let mut mapped_call = input.call.clone();
    mapped_call.optional = mapped;
    Ok(mapped_call)
}

async fn supported(
    input: &Inputs<'_>,
    parent: &ChatParams<'_>,
    env: &mut Environment<'_>,
    catalogs: &CatalogSources<'_>,
) -> Vec<&'static str> {
    let model = &input.call.model;
    #[rustfmt::skip]
    let dynamic=match input.call.tag{
        Tag::Converse|Tag::Nova=>supported_openai_params(model,env,catalogs).await,
        Tag::Mantle if input.call.target.is_none()=>MantleChatConfig::new(None).supported_params(model,parent.catalog,env).await,
        Tag::OpenAi=>return parent.config.supported_params(model,parent.catalog),
        Tag::RuntimeChatCompletions=>return params::supported_params(parent.config,parent.catalog,model,env).await,
        Tag::AnthropicClaude=>return claude::get_supported_openai_params(model,env,catalogs).await,
        tag @ (Tag::Titan|Tag::Anthropic|Tag::Llama|Tag::Ai21|Tag::Cohere|Tag::Mistral|Tag::TwelveLabs|Tag::Qwen3|Tag::Qwen2|Tag::Invoke|Tag::InvokeAgent|Tag::DeepSeekR1|Tag::Moonshot|Tag::AgentCore|Tag::ClaudePlatform|Tag::Mantle)=>return family_names(tag).to_vec(),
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
    CHAT_STANDARD_PARAMETER_NAMES
}

pub(super) fn map_family(
    tag: Tag,
    model: &str,
    requested: ParamMap,
    mut existing: ParamMap,
    drop: DropParams,
) -> Result<ParamMap, OperationError> {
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
